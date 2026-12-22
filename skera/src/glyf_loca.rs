//! impl subset() for glyf and loca
#[cfg(test)]
mod extended_tests;

use crate::{
    serialize::{SerializeErrorFlags, Serializer},
    Plan, Subset,
    SubsetError::{self, SubsetTableError},
    SubsetFlags,
};
use read_fonts::{
    tables::{
        glyf::{
            CompositeGlyph, CompositeGlyphFlags, Glyf,
            Glyph::{self, Composite, Simple},
            SimpleGlyph, SimpleGlyphFlags,
        },
        head::Head,
        loca::Loca,
    },
    types::{GlyphId, Scalar, Tag, Uint24},
    FontRef, TableProvider, TopLevelTable,
};
use write_fonts::FontBuilder;

pub(crate) const GLYF: Tag = Tag::new(b"GLYF");
pub(crate) const LOCA: Tag = Tag::new(b"LOCA");

// reference: subset() for glyf/loca/head in harfbuzz
// https://github.com/harfbuzz/harfbuzz/blob/a070f9ebbe88dc71b248af9731dd49ec93f4e6e6/src/OT/glyf/glyf.hh#L77
impl Subset for Glyf<'_> {
    fn subset(
        &self,
        plan: &Plan,
        font: &FontRef,
        s: &mut Serializer,
        builder: &mut FontBuilder,
    ) -> Result<(), SubsetError> {
        subset_glyf(self, plan, font, s, builder, false)
    }
}

pub(crate) fn subset_glyf(
    glyf: &Glyf<'_>,
    plan: &Plan,
    font: &FontRef,
    s: &mut Serializer,
    builder: &mut FontBuilder,
    extended: bool,
) -> Result<(), SubsetError> {
    let result = subset_glyf_inner(glyf, plan, font, s, builder, extended);
    if result.is_err() {
        s.set_err(SerializeErrorFlags::SERIALIZE_ERROR_OTHER);
    }
    result
}

fn subset_glyf_inner(
    glyf: &Glyf<'_>,
    plan: &Plan,
    font: &FontRef,
    s: &mut Serializer,
    builder: &mut FontBuilder,
    extended: bool,
) -> Result<(), SubsetError> {
    // The retained glyphs are more of glyf than the plan allows; see
    // MAX_GLYF_BYTES_FACTOR.
    if plan.layout_ops_exceeded.contains(Glyf::TAG) {
        return Err(SubsetTableError(if extended { GLYF } else { Glyf::TAG }));
    }
    let loca_tag = if extended { LOCA } else { Loca::TAG };
    let loca = if extended {
        font.loca_extended(None)
    } else {
        font.loca(None)
    }
    .or(Err(SubsetTableError(loca_tag)))?;
    let head = font.head().or(Err(SubsetTableError(Head::TAG)))?;

    let mut subset_glyphs = Vec::with_capacity(plan.new_to_old_gid_list.len());
    let mut max_offset: u32 = 0;
    // Unmapped GIDs are still rejected during serialization.
    let all_fit_u16 = plan.num_output_glyphs <= u16::MAX as usize + 1;
    let lower_gid_24 = LowerGid24 {
        all_fit_u16,
        identity_gids: extended
            && !all_fit_u16
            && (plan
                .subset_flags
                .contains(SubsetFlags::SUBSET_FLAGS_RETAIN_GIDS)
                || plan.has_identity_glyph_map()),
    };

    for (new_gid, old_gid) in &plan.new_to_old_gid_list {
        match loca.get(*old_gid, glyf) {
            Some(g) => {
                if *old_gid == GlyphId::NOTDEF
                    && *new_gid == GlyphId::NOTDEF
                    && !plan
                        .subset_flags
                        .contains(SubsetFlags::SUBSET_FLAGS_NOTDEF_OUTLINE)
                {
                    subset_glyphs.push(SubsetGlyph::Empty);
                    continue;
                }

                let Some(glyph) = g.into_glyph() else {
                    subset_glyphs.push(SubsetGlyph::Empty);
                    continue;
                };
                let subset_glyph = if extended {
                    SubsetGlyph::new_extended(&glyph, plan, lower_gid_24)
                } else {
                    SubsetGlyph::new(&glyph, plan)
                };
                let trimmed_len = subset_glyph.len();
                max_offset = max_offset
                    .checked_add(
                        u32::try_from(padded_size(trimmed_len))
                            .map_err(|_| SubsetTableError(Glyf::TAG))?,
                    )
                    .ok_or(SubsetTableError(Glyf::TAG))?;
                subset_glyphs.push(subset_glyph);
            }
            None => {
                return Err(SubsetTableError(Glyf::TAG));
            }
        }
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/blob/a69b43c1f/src/OT/glyf/glyf.hh#L146>
    let force_long_loca = plan
        .subset_flags
        .contains(SubsetFlags::SUBSET_FLAGS_IFTB_REQUIREMENTS);
    let loca_format: u8 = if !force_long_loca && max_offset < 0x1FFFF {
        0
    } else {
        1
    };
    let loca_out = write_glyf_loca(plan, s, loca_format, &subset_glyphs)?;

    let head_out = subset_head(&head, loca_format);

    builder.add_raw(loca_tag, loca_out);
    builder.add_raw(Head::TAG, head_out);
    Ok(())
}

fn padded_size(len: usize) -> usize {
    len + len % 2
}

// glyf data is written into the serializer, returning loca data to be added by FontBuilder
fn write_glyf_loca(
    plan: &Plan,
    s: &mut Serializer,
    loca_format: u8,
    subset_glyphs: &[SubsetGlyph<'_>],
) -> Result<Vec<u8>, SubsetError> {
    let entry_size = if loca_format == 0 { 2 } else { 4 };
    let total_len = (plan.num_output_glyphs + 1) * entry_size;
    let mut loca_out = vec![0u8; total_len];

    let init_len = s.length();
    let mut last: usize = 0;
    if loca_format == 0 {
        let mut offset: u32 = 0;
        let mut value = 0_u16.to_be_bytes();
        for ((new_gid, _), g) in plan.new_to_old_gid_list.iter().zip(subset_glyphs) {
            let gid = new_gid.to_u32() as usize;

            while last < gid {
                let pos = (last + 1) * 2;
                loca_out[pos..pos + 2].copy_from_slice(&value);
                last += 1;
            }
            let padded_len = padded_size(g.len());
            offset += padded_len as u32;
            value = ((offset >> 1) as u16).to_be_bytes();
            let pos = (last + 1) * 2;
            loca_out[pos..pos + 2].copy_from_slice(&value);
            g.serialize(s, plan)?;
            if padded_len > g.len() {
                s.embed_bytes(&[0])
                    .map_err(|_| SubsetError::SubsetTableError(Glyf::TAG))?;
            }

            last += 1;
        }

        while last < plan.num_output_glyphs {
            let pos = (last + 1) * 2;
            loca_out[pos..pos + 2].copy_from_slice(&value);
            last += 1;
        }
    } else {
        let mut offset: u32 = 0;
        let mut value = 0_u32.to_be_bytes();
        for ((new_gid, _), g) in plan.new_to_old_gid_list.iter().zip(subset_glyphs) {
            let gid = new_gid.to_u32() as usize;

            while last < gid {
                let pos = (last + 1) * 4;
                loca_out[pos..pos + 4].copy_from_slice(&value);
                last += 1;
            }
            offset += g.len() as u32;
            value = offset.to_be_bytes();
            let pos = (last + 1) * 4;
            loca_out[pos..pos + 4].copy_from_slice(&value);

            g.serialize(s, plan)?;

            last += 1;
        }

        while last < plan.num_output_glyphs {
            let pos = (last + 1) * 4;
            loca_out[pos..pos + 4].copy_from_slice(&value);
            last += 1;
        }
    }

    // As a special case when all glyph in the font are empty, add a zero byte to the table,
    // so that OTS doesn’t reject it, and to make the table work on Windows as well.
    // See https://github.com/khaledhosny/ots/issues/52
    if init_len == s.length() {
        s.embed_bytes(&[0])
            .map_err(|_| SubsetError::SubsetTableError(Glyf::TAG))?;
    }

    Ok(loca_out)
}

#[derive(Clone, Copy, Default)]
struct LowerGid24 {
    all_fit_u16: bool,
    identity_gids: bool,
}

enum SubsetGlyph<'a> {
    Empty,
    Simple(SimpleSubsetGlyph<'a>),
    // Encode `extended` in the discriminant instead of a bool field so no
    // 1-byte field overlaps `SimpleSubsetGlyph`'s 8-byte slice words and
    // triggers byte-splitting in enum SROA. Lowercase composites never shrink.
    Composite(&'a [u8]),
    ExtendedComposite { bytes: &'a [u8], out_len: usize },
}

impl<'a> SubsetGlyph<'a> {
    fn new(glyph: &Glyph<'a>, plan: &Plan) -> Self {
        match glyph {
            Simple(glyph) => SimpleSubsetGlyph::new(glyph, plan)
                .map(Self::Simple)
                .unwrap_or(Self::Empty),
            Composite(glyph) => trim_composite_glyph::<false>(glyph, plan, LowerGid24::default())
                .map(|(bytes, _)| Self::Composite(bytes))
                .unwrap_or(Self::Empty),
        }
    }

    fn new_extended(glyph: &Glyph<'a>, plan: &Plan, lower: LowerGid24) -> Self {
        match glyph {
            Simple(_) => Self::new(glyph, plan),
            Composite(glyph) => trim_extended_composite_glyph(glyph, plan, lower)
                .map(|(bytes, out_len)| Self::ExtendedComposite { bytes, out_len })
                .unwrap_or(Self::Empty),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Simple(glyph) => glyph.len(),
            Self::Composite(bytes) => bytes.len(),
            Self::ExtendedComposite { out_len, .. } => *out_len,
        }
    }

    fn serialize(&self, s: &mut Serializer, plan: &Plan) -> Result<(), SubsetError> {
        match self {
            Self::Empty => Ok(()),
            Self::Simple(glyph) => glyph.serialize(s),
            Self::Composite(bytes) => serialize_composite_glyph::<false>(s, bytes, plan),
            Self::ExtendedComposite { bytes, out_len } => {
                serialize_extended_composite_glyph(s, bytes, *out_len, plan)
            }
        }
    }
}

struct SimpleSubsetGlyph<'a> {
    header: &'a [u8],
    instructions: &'a [u8],
    glyph_data: &'a [u8],
    drop_hinting: bool,
    set_overlaps_flag: bool,
}

impl<'a> SimpleSubsetGlyph<'a> {
    fn new(g: &SimpleGlyph<'a>, plan: &Plan) -> Option<Self> {
        let num_coords = g.end_pts_of_contours().last()?.get() as usize + 1;
        let glyph_data = g.glyph_data();
        let glyph_data = glyph_data.get(..trim_simple_glyph_padding(glyph_data, num_coords))?;
        if glyph_data.is_empty() {
            return None;
        }

        let glyph_bytes = g.offset_data().as_bytes();
        let header_len = 10 + 2 * g.end_pts_of_contours().len() + 2;
        let drop_hinting = plan
            .subset_flags
            .contains(SubsetFlags::SUBSET_FLAGS_NO_HINTING);
        let set_overlaps_flag = plan
            .subset_flags
            .contains(SubsetFlags::SUBSET_FLAGS_SET_OVERLAPS_FLAG);

        let (header, instructions, glyph_data) = if !drop_hinting && !set_overlaps_flag {
            let total_len = header_len + g.instruction_length() as usize + glyph_data.len();
            (&[][..], &[][..], glyph_bytes.get(..total_len)?)
        } else {
            let header = glyph_bytes.get(..header_len)?;
            let instructions = if drop_hinting {
                &[]
            } else {
                glyph_bytes.get(header_len..header_len + g.instruction_length() as usize)?
            };
            (header, instructions, glyph_data)
        };

        Some(Self {
            header,
            instructions,
            glyph_data,
            drop_hinting,
            set_overlaps_flag,
        })
    }

    fn len(&self) -> usize {
        self.header.len() + self.instructions.len() + self.glyph_data.len()
    }

    fn serialize(&self, s: &mut Serializer) -> Result<(), SubsetError> {
        let map_err = |_| SubsetTableError(Glyf::TAG);
        if !self.drop_hinting && !self.set_overlaps_flag {
            return s.embed_bytes(self.glyph_data).map(|_| ()).map_err(map_err);
        }

        if self.drop_hinting {
            s.embed_bytes(&self.header[..self.header.len() - 2])
                .map_err(map_err)?;
            s.embed(0_u16).map_err(map_err)?;
        } else {
            s.embed_bytes(self.header).map_err(map_err)?;
            s.embed_bytes(self.instructions).map_err(map_err)?;
        }

        if self.set_overlaps_flag {
            s.embed(self.glyph_data[0] | SimpleGlyphFlags::OVERLAP_SIMPLE.bits())
                .map_err(map_err)?;
            s.embed_bytes(&self.glyph_data[1..]).map_err(map_err)?;
        } else {
            s.embed_bytes(self.glyph_data).map_err(map_err)?;
        }
        Ok(())
    }
}

fn lowers_gid_24(old_gid: GlyphId, plan: &Plan, identity_gids: bool) -> bool {
    if identity_gids {
        u16::try_from(old_gid.to_u32()).is_ok()
    } else {
        plan.glyph_map
            .get(&old_gid)
            .is_some_and(|new_gid| u16::try_from(new_gid.to_u32()).is_ok())
    }
}

// Keep extended composite trimming out of `subset_glyf` so the lowercase
// `glyf` loop stays compact and specialized on `EXTENDED = false`.
#[inline(never)]
fn trim_extended_composite_glyph<'a>(
    g: &CompositeGlyph<'a>,
    plan: &Plan,
    mut lower: LowerGid24,
) -> Option<(&'a [u8], usize)> {
    // Honor RETAIN_GIDS for direct callers passing identity_gids = false;
    // subset_glyf_inner also checks it first to skip has_identity_glyph_map().
    lower.identity_gids |= plan
        .subset_flags
        .contains(SubsetFlags::SUBSET_FLAGS_RETAIN_GIDS);
    trim_composite_glyph::<true>(g, plan, lower)
}

fn trim_composite_glyph<'a, const EXTENDED: bool>(
    g: &CompositeGlyph<'a>,
    plan: &Plan,
    lower: LowerGid24,
) -> Option<(&'a [u8], usize)> {
    let glyph_bytes = g.offset_data().as_bytes();
    let len = glyph_bytes.len();
    if len < 10 {
        return None;
    }

    let mut more = true;
    let mut we_have_instructions = false;
    let mut i: usize = 10;
    let mut lowered: usize = 0;

    while more {
        if i + 4 > len {
            return None;
        }
        let flags = CompositeGlyphFlags::from_bits_truncate(u16::from_be_bytes([
            glyph_bytes[i],
            glyph_bytes[i + 1],
        ]));

        if flags.contains(CompositeGlyphFlags::WE_HAVE_INSTRUCTIONS) {
            we_have_instructions = true;
        }

        // Leave unmapped component GIDs for serialize_composite_glyph to reject
        // rather than turning the composite into an empty glyph.
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/491068d61dda1afbba60f7878a5c79b9897fb5da>
        let (old_gid, gid_len) = component_gid(glyph_bytes.get(i + 2..)?, flags, EXTENDED)?;
        if EXTENDED
            && gid_len == 3
            && (lower.all_fit_u16 || lowers_gid_24(old_gid, plan, lower.identity_gids))
        {
            lowered += 1;
        }

        i += 2 + gid_len + component_args_len(flags);

        more = flags.contains(CompositeGlyphFlags::MORE_COMPONENTS);
    }

    if we_have_instructions
        && !plan
            .subset_flags
            .contains(SubsetFlags::SUBSET_FLAGS_NO_HINTING)
    {
        if i + 2 > len {
            return None;
        }
        let instruction_len = u16::from_be_bytes([glyph_bytes[i], glyph_bytes[i + 1]]) as usize;
        i += 2 + instruction_len;
    }

    if i > len {
        return None;
    }

    Some((glyph_bytes.get(..i)?, i - lowered))
}

fn adjusted_component_flags(
    orig_flags: u16,
    is_first: bool,
    drop_hinting: bool,
    set_overlaps_flag: bool,
) -> u16 {
    let mut flags = orig_flags;
    if drop_hinting {
        flags &= !CompositeGlyphFlags::WE_HAVE_INSTRUCTIONS.bits();
    }
    // only set overlaps flag on the first component
    if set_overlaps_flag && is_first {
        flags |= CompositeGlyphFlags::OVERLAP_COMPOUND.bits();
    }
    flags
}

// Keep extended composite serialization out of `SubsetGlyph::serialize` so
// the lowercase `glyf` path stays specialized on `EXTENDED = false`.
#[inline(never)]
fn serialize_extended_composite_glyph(
    s: &mut Serializer,
    bytes: &[u8],
    out_len: usize,
    plan: &Plan,
) -> Result<(), SubsetError> {
    if out_len < bytes.len() {
        return serialize_composite_glyph_compacted(s, bytes, out_len, plan);
    }
    if out_len != bytes.len() {
        return Err(SubsetTableError(GLYF));
    }
    serialize_composite_glyph::<true>(s, bytes, plan)
}

fn serialize_composite_glyph<const EXTENDED: bool>(
    s: &mut Serializer,
    bytes: &[u8],
    plan: &Plan,
) -> Result<(), SubsetError> {
    let err = || SubsetTableError(if EXTENDED { GLYF } else { Glyf::TAG });
    let start = s.embed_bytes(bytes).map_err(|_| err())?;
    let out = s.get_mut_data(start..start + bytes.len()).ok_or_else(err)?;

    let drop_hinting = plan
        .subset_flags
        .contains(SubsetFlags::SUBSET_FLAGS_NO_HINTING);
    let set_overlaps_flag = plan
        .subset_flags
        .contains(SubsetFlags::SUBSET_FLAGS_SET_OVERLAPS_FLAG);

    let mut more = true;
    let mut i: usize = 10;
    let len = out.len();

    while more {
        if i + 4 > len {
            return Err(err());
        }
        let orig_flags = u16::from_be_bytes([out[i], out[i + 1]]);
        let flags = adjusted_component_flags(orig_flags, i == 10, drop_hinting, set_overlaps_flag);
        if flags != orig_flags {
            out[i..i + 2].copy_from_slice(&flags.to_be_bytes());
        }

        let comp_flags = CompositeGlyphFlags::from_bits_truncate(orig_flags);
        let (old_gid, gid_len) =
            component_gid(&out[i + 2..], comp_flags, EXTENDED).ok_or_else(err)?;
        let new_gid = plan.glyph_map.get(&old_gid).ok_or_else(err)?.to_u32();
        if EXTENDED && gid_len == 3 {
            let new_gid = Uint24::try_from(new_gid as usize).map_err(|_| err())?;
            out[i + 2..i + 5].copy_from_slice(&new_gid.to_be_bytes());
        } else {
            let new_gid = u16::try_from(new_gid).map_err(|_| err())?;
            out[i + 2..i + 4].copy_from_slice(&new_gid.to_be_bytes());
        }

        i += 2 + gid_len + component_args_len(comp_flags);
        more = comp_flags.contains(CompositeGlyphFlags::MORE_COMPONENTS);
    }

    Ok(())
}

#[inline]
fn copy_fixed<const N: usize>(dst: &mut [u8], src: &[u8]) {
    if let (Ok(d), Ok(s)) = (
        <&mut [u8; N]>::try_from(&mut *dst),
        <&[u8; N]>::try_from(src),
    ) {
        *d = *s;
    } else {
        dst.copy_from_slice(src);
    }
}

#[inline]
fn copy_component_args(dst: &mut [u8], src: &[u8]) {
    // `component_args_len` returns 2, 4, 6, 8, 10, or 12 bytes; dispatch on
    // fixed widths to avoid per-component `memcpy` calls and register spills.
    debug_assert_eq!(dst.len(), src.len());
    match src.len() {
        2 => copy_fixed::<2>(dst, src),
        4 => copy_fixed::<4>(dst, src),
        6 => copy_fixed::<6>(dst, src),
        8 => copy_fixed::<8>(dst, src),
        10 => copy_fixed::<10>(dst, src),
        12 => copy_fixed::<12>(dst, src),
        _ => dst.copy_from_slice(src),
    }
}

// Lower 24-bit GLYF component IDs to 16-bit when at least one remapped ID fits
// in u16 (`out_len < bytes.len()`, so `extended` is always true). Unlike
// HarfBuzz (SubsetGlyph.hh), skera computes `out_len` before writing LOCA, so
// the glyph shrinks directly without trailing padding.
// ref: <https://github.com/harfbuzz/harfbuzz/commit/219e739c9f21a16942162a53935f1dfbaf0414fa>
// ref: <https://github.com/harfbuzz/harfbuzz/commit/5864b07dcf021e62e5686666c73c1839f62edc82>
#[inline(never)]
fn serialize_composite_glyph_compacted(
    s: &mut Serializer,
    bytes: &[u8],
    out_len: usize,
    plan: &Plan,
) -> Result<(), SubsetError> {
    let err = || SubsetTableError(GLYF);
    let (src_header, mut src) = bytes.split_at_checked(10).ok_or_else(err)?;
    if out_len < 10 {
        return Err(err());
    }
    let start = s.allocate_size(out_len, false).map_err(|_| err())?;
    let out = s.get_mut_data(start..start + out_len).ok_or_else(err)?;
    let (dst_header, mut dst) = out.split_at_mut_checked(10).ok_or_else(err)?;
    dst_header.copy_from_slice(src_header);

    let drop_hinting = plan
        .subset_flags
        .contains(SubsetFlags::SUBSET_FLAGS_NO_HINTING);
    let set_overlaps_flag = plan
        .subset_flags
        .contains(SubsetFlags::SUBSET_FLAGS_SET_OVERLAPS_FLAG);

    let mut is_first = true;
    let mut more = true;

    while more {
        let (flags_bytes, after_flags) = src.split_at_checked(2).ok_or_else(err)?;
        let orig_flags = u16::from_be_bytes([flags_bytes[0], flags_bytes[1]]);
        let mut flags =
            adjusted_component_flags(orig_flags, is_first, drop_hinting, set_overlaps_flag);
        is_first = false;

        let comp_flags = CompositeGlyphFlags::from_bits_truncate(orig_flags);
        let (old_gid, gid_len) = component_gid(after_flags, comp_flags, true).ok_or_else(err)?;
        let after_gid = &after_flags[gid_len..];
        let new_gid = plan.glyph_map.get(&old_gid).ok_or_else(err)?.to_u32();

        let (src_args, next_src) = after_gid
            .split_at_checked(component_args_len(comp_flags))
            .ok_or_else(err)?;
        let after_dst_gid = match (gid_len, u16::try_from(new_gid)) {
            (3, Err(_)) => {
                let wide = Uint24::try_from(new_gid as usize).map_err(|_| err())?;
                let (head, rest) = dst.split_at_mut_checked(5).ok_or_else(err)?;
                head[..2].copy_from_slice(&flags.to_be_bytes());
                head[2..5].copy_from_slice(&wide.to_be_bytes());
                rest
            }
            (_, Ok(narrow)) => {
                if gid_len == 3 {
                    flags &= !CompositeGlyphFlags::GID_IS_24_BIT.bits();
                }
                let (head, rest) = dst.split_at_mut_checked(4).ok_or_else(err)?;
                head[..2].copy_from_slice(&flags.to_be_bytes());
                head[2..4].copy_from_slice(&narrow.to_be_bytes());
                rest
            }
            (_, Err(_)) => return Err(err()),
        };
        let (dst_args, next_dst) = after_dst_gid
            .split_at_mut_checked(src_args.len())
            .ok_or_else(err)?;
        copy_component_args(dst_args, src_args);

        src = next_src;
        dst = next_dst;
        more = comp_flags.contains(CompositeGlyphFlags::MORE_COMPONENTS);
    }

    if dst.len() != src.len() {
        return Err(err());
    }
    if !src.is_empty() {
        dst.copy_from_slice(src);
    }
    Ok(())
}

/// Iterates component glyph IDs of a composite glyph, honoring
/// `GID_IS_24_BIT` only when `extended` is true (uppercase `GLYF`).
// ref: <https://github.com/harfbuzz/harfbuzz/commit/5864b07dcf021e62e5686666c73c1839f62edc82>
pub(crate) fn composite_component_gids<'a>(
    g: &CompositeGlyph<'a>,
    extended: bool,
) -> impl Iterator<Item = GlyphId> + 'a {
    let mut rest = g.component_data();
    core::iter::from_fn(move || {
        let flags_bytes = rest.get(..2)?;
        let flags = CompositeGlyphFlags::from_bits_truncate(u16::from_be_bytes([
            flags_bytes[0],
            flags_bytes[1],
        ]));
        let (gid, gid_len) = component_gid(&rest[2..], flags, extended)?;
        let step = 2 + gid_len + component_args_len(flags);
        rest = rest.get(step..)?;
        if !flags.contains(CompositeGlyphFlags::MORE_COMPONENTS) {
            rest = &[];
        }
        Some(gid)
    })
}

fn component_args_len(flags: CompositeGlyphFlags) -> usize {
    let args = if flags.contains(CompositeGlyphFlags::ARG_1_AND_2_ARE_WORDS) {
        4
    } else {
        2
    };
    let transform = if flags.contains(CompositeGlyphFlags::WE_HAVE_A_SCALE) {
        2
    } else if flags.contains(CompositeGlyphFlags::WE_HAVE_AN_X_AND_Y_SCALE) {
        4
    } else if flags.contains(CompositeGlyphFlags::WE_HAVE_A_TWO_BY_TWO) {
        8
    } else {
        0
    };
    args + transform
}

// GID_IS_24_BIT is only defined in uppercase GLYF; bit 13 is reserved in glyf.
// ref: <https://github.com/harfbuzz/harfbuzz/commit/5864b07dcf021e62e5686666c73c1839f62edc82>
fn component_gid(
    bytes: &[u8],
    flags: CompositeGlyphFlags,
    extended: bool,
) -> Option<(GlyphId, usize)> {
    if extended && flags.contains(CompositeGlyphFlags::GID_IS_24_BIT) {
        Some((GlyphId::new(Uint24::read(bytes.get(..3)?)?.to_u32()), 3))
    } else {
        Some((GlyphId::new(u32::from(u16::read(bytes.get(..2)?)?)), 2))
    }
}

// trim padding bytes for simple glyphs, return trimmed length of the raw data for flags & x/y coordinates
fn trim_simple_glyph_padding(glyph_data: &[u8], num_coords: usize) -> usize {
    const REPEAT: u8 = SimpleGlyphFlags::REPEAT_FLAG.bits();
    // Flags are processed in runs of up to this many bytes.
    const RUN: usize = 64;

    let length = glyph_data.len();
    let mut coord_bytes: usize = 0;
    let mut coords_with_flags: usize = 0;
    let mut i: usize = 0;
    while i < length && coords_with_flags < num_coords {
        // A flag without REPEAT_FLAG describes exactly one point, so a run of such
        // flags, capped at the number of points left, can be summed in bulk. This
        // is the hot loop for glyphs with many points; the bulk sum vectorizes.
        let n = (num_coords - coords_with_flags).min(length - i).min(RUN);
        let run = &glyph_data[i..i + n];
        let k = if run.iter().fold(0, |acc, f| acc | f) & REPEAT == 0 {
            n
        } else {
            run.iter().position(|f| f & REPEAT != 0).unwrap_or(n)
        };
        // at most RUN * 4 = 256, so summing in u16 is enough and vectorizes well
        coord_bytes += run[..k]
            .iter()
            .map(|&f| coord_bytes_for_flag(f) as u16)
            .sum::<u16>() as usize;
        coords_with_flags += k;
        i += k;

        if k < n {
            // glyph_data[i] has REPEAT_FLAG
            let flag_byte = glyph_data[i];
            i += 1;
            if i >= length {
                return 0;
            }
            let repeat = glyph_data[i] as usize + 1;
            i += 1;
            coord_bytes += coord_bytes_for_flag(flag_byte) as usize * repeat;
            coords_with_flags += repeat;
        }
    }

    if num_coords != coords_with_flags {
        return 0;
    }
    i + coord_bytes
}

/// Number of x and y coordinate bytes for one point with this flag, computed
/// without branches or a table lookup so it vectorizes.
#[inline]
fn coord_bytes_for_flag(flag: u8) -> u8 {
    // x: 1 byte if X_SHORT (0x02), else 0 if X_IS_SAME (0x10), else 2
    // y: 1 byte if Y_SHORT (0x04), else 0 if Y_IS_SAME (0x20), else 2
    let x_short = (flag >> 1) & 1;
    let y_short = (flag >> 2) & 1;
    let x_long = ((flag >> 1) | (flag >> 4)) & 1 ^ 1;
    let y_long = ((flag >> 2) | (flag >> 5)) & 1 ^ 1;
    x_short + y_short + 2 * (x_long + y_long)
}

fn subset_head(head: &Head, loca_format: u8) -> Vec<u8> {
    let mut out = head.offset_data().as_bytes().to_owned();
    out.get_mut(50..52)
        .unwrap()
        .copy_from_slice(&[0, loca_format]);
    out
}

#[cfg(test)]
mod test {
    use super::*;

    /// The original, flag-at-a-time implementation, kept as a reference.
    fn reference_trim_simple_glyph_padding(glyph_data: &[u8], num_coords: usize) -> usize {
        const COORD_BYTES: [u8; 256] = {
            let mut table = [0u8; 256];
            let mut i = 0;
            while i < 256 {
                let x = if (i & 0x02) != 0 {
                    1
                } else if (i & 0x10) == 0 {
                    2
                } else {
                    0
                };
                let y = if (i & 0x04) != 0 {
                    1
                } else if (i & 0x20) == 0 {
                    2
                } else {
                    0
                };
                table[i] = x + y;
                i += 1;
            }
            table
        };

        let mut coord_bytes: usize = 0;
        let mut coords_with_flags: u32 = 0;
        let length = glyph_data.len();
        let mut i: usize = 0;
        while i < length {
            let flag_byte = glyph_data[i];
            i += 1;
            let mut repeat: u32 = 1;
            if flag_byte & SimpleGlyphFlags::REPEAT_FLAG.bits() != 0 {
                if i >= length {
                    return 0;
                }
                repeat = glyph_data[i] as u32 + 1;
                i += 1;
            }
            coord_bytes += COORD_BYTES[flag_byte as usize] as usize * repeat as usize;
            coords_with_flags += repeat;
            if coords_with_flags >= num_coords as u32 {
                break;
            }
        }
        if num_coords as u32 != coords_with_flags {
            return 0;
        }
        i + coord_bytes
    }

    #[test]
    fn coord_bytes_for_flag_matches_spec() {
        for flag in 0..=255u8 {
            let x = if flag & 0x02 != 0 {
                1
            } else if flag & 0x10 == 0 {
                2
            } else {
                0
            };
            let y = if flag & 0x04 != 0 {
                1
            } else if flag & 0x20 == 0 {
                2
            } else {
                0
            };
            assert_eq!(coord_bytes_for_flag(flag), x + y, "flag {flag:#04x}");
        }
    }

    #[test]
    fn trim_simple_glyph_padding_matches_reference() {
        // deterministic pseudo-random flag streams with varying repeat density,
        // point counts around the real one, and truncated/padded data
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for case in 0..2000 {
            let repeat_one_in = [1, 2, 8, 64, u64::MAX][case % 5];
            let num_flags = (next() % 300) as usize;
            let mut data = Vec::new();
            let mut points = 0u32;
            for _ in 0..num_flags {
                let mut flag = (next() as u8) & !SimpleGlyphFlags::REPEAT_FLAG.bits();
                if next() % repeat_one_in == 0 {
                    flag |= SimpleGlyphFlags::REPEAT_FLAG.bits();
                    let repeat = next() as u8;
                    data.push(flag);
                    data.push(repeat);
                    points += repeat as u32 + 1;
                } else {
                    data.push(flag);
                    points += 1;
                }
            }
            // coordinate bytes plus up to 3 bytes of padding, sometimes truncated
            let extra = (next() % 600) as usize;
            data.extend(std::iter::repeat_n(0u8, extra));
            let num_coords = match next() % 4 {
                0 => points.saturating_sub(1),
                1 => points + 1,
                _ => points,
            }
            .min(u16::MAX as u32 + 1) as usize;
            assert_eq!(
                trim_simple_glyph_padding(&data, num_coords),
                reference_trim_simple_glyph_padding(&data, num_coords),
                "case {case}"
            );
        }
    }

    // `num_sharing` glyphs, the even glyph ids, that are each the whole of a
    // glyf table of one simple glyph.
    fn subset_font_with_shared_glyph(num_sharing: u16) -> Result<Vec<u8>, SubsetError> {
        use crate::{subset_font, IntSet};

        let num_points = 1000_u16;
        let mut glyf = vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        glyf.extend((num_points - 1).to_be_bytes());
        glyf.extend([0, 0]);
        // One point each: REPEAT_FLAG with a repeat count of 0, no coordinate
        // bytes. The flags stop one point short, so the glyph is walked to its
        // end and then written as empty, which keeps the output within
        // max_subset_table_size however many glyph ids share the glyph.
        glyf.extend([0x38, 0].repeat(num_points as usize - 1));
        let glyf_len = glyf.len() as u32;

        // 0, L, 0, L, ...: every even glyph id is the whole of glyf
        let num_glyphs = 2 * num_sharing;
        let loca: Vec<u8> = (0..=num_glyphs)
            .flat_map(|i| (if i % 2 == 0 { 0 } else { glyf_len }).to_be_bytes())
            .collect();
        let fixture = FontRef::new(font_test_data::GLYF_COMPONENTS).unwrap();
        let mut head = fixture.head().unwrap().offset_data().as_bytes().to_vec();
        head[50..52].copy_from_slice(&1_i16.to_be_bytes());
        let mut maxp = vec![0, 0, 0x50, 0];
        maxp.extend(num_glyphs.to_be_bytes());

        let mut builder = FontBuilder::new();
        builder.add_raw(Glyf::TAG, glyf);
        builder.add_raw(Loca::TAG, loca);
        builder.add_raw(Head::TAG, head);
        builder.add_raw(Tag::new(b"maxp"), maxp);
        let bytes = builder.build();
        let font = FontRef::new(&bytes).unwrap();

        let gids = (0..num_glyphs).step_by(2).map(GlyphId::from).collect();
        let empty_tags = IntSet::empty();
        let plan = Plan::new(
            &gids,
            &IntSet::empty(),
            &font,
            SubsetFlags::SUBSET_FLAGS_NOTDEF_OUTLINE,
            &empty_tags,
            &empty_tags,
            &empty_tags,
            &IntSet::empty(),
            &IntSet::empty(),
        );
        subset_font(&font, &plan)
    }

    #[test]
    fn shared_glyph_data_is_limited() {
        // 16 is MAX_GLYF_BYTES_FACTOR
        assert!(subset_font_with_shared_glyph(16).is_ok());
        assert!(matches!(
            subset_font_with_shared_glyph(17),
            Err(SubsetTableError(Glyf::TAG))
        ));
    }

    #[test]
    fn test_subset_simple_glyph_trim_padding() {
        let plan = Plan::default();
        let font = FontRef::new(font_test_data::GLYF_COMPONENTS).unwrap();

        let loca = font.loca(None).unwrap();
        let glyf = font.glyf().unwrap();
        let glyph = loca
            .get(GlyphId::from(1_u16), &glyf)
            .and_then(|g| g.into_glyph())
            .unwrap();

        let subset_glyph = SubsetGlyph::new(&glyph, &plan);
        assert_eq!(subset_glyph.len(), 23);
        let mut s = Serializer::new(1024).unwrap();
        subset_glyph.serialize(&mut s, &plan).unwrap();
        assert_eq!(
            s.copy_bytes(),
            [
                0x0, 0x1, 0x0, 0xfa, 0x0, 0x32, 0x1, 0x77, 0x0, 0x64, 0x0, 0x3, 0x0, 0x0, 0x37,
                0x33, 0x15, 0x23, 0xfa, 0x7d, 0x7d, 0x64, 0x32
            ]
        );
    }

    #[test]
    fn test_subset_simple_glyph_max_end_pt() {
        use read_fonts::{FontData, FontRead};

        let plan = Plan::default();

        // Truncated simple glyph declaring endPtsOfContours[0] = 0xFFFF (65536 points):
        // must become empty rather than overflow u16 on `last + 1`.
        let truncated = [
            0x00, 0x01, // numberOfContours = 1
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // bbox
            0xff, 0xff, // endPtsOfContours[0] = 65535
            0x00, 0x00, // instructionLength = 0
            0x01, 0x00, // truncated flags/coords
        ];
        let glyph = Glyph::Simple(SimpleGlyph::read(FontData::new(&truncated)).unwrap());
        assert_eq!(SubsetGlyph::new(&glyph, &plan).len(), 0);

        // Complete 65536-point simple glyph (256 repeat runs of 256 zero-byte points)
        // followed by 3 trailing padding bytes: padding is trimmed and the glyph is kept.
        let mut full = vec![
            0x00, 0x01, // numberOfContours = 1
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // bbox
            0xff, 0xff, // endPtsOfContours[0] = 65535
            0x00, 0x00, // instructionLength = 0
        ];
        // REPEAT_FLAG | X_IS_SAME | Y_IS_SAME = 0x38, repeat count 255 => 256 points per pair
        full.extend([0x38, 0xff].repeat(256));
        let expected_len = full.len();
        full.extend([0x00, 0x00, 0x00]); // trailing padding
        let glyph = Glyph::Simple(SimpleGlyph::read(FontData::new(&full)).unwrap());
        assert_eq!(SubsetGlyph::new(&glyph, &plan).len(), expected_len);
    }

    #[test]
    fn test_subset_composite_glyph_trim_padding() {
        let mut plan = Plan::default();
        let font = FontRef::new(font_test_data::GLYF_COMPONENTS).unwrap();

        let loca = font.loca(None).unwrap();
        let glyf = font.glyf().unwrap();
        let glyph = loca
            .get(GlyphId::from(4_u16), &glyf)
            .and_then(|g| g.into_glyph())
            .unwrap();
        plan.glyph_map
            .insert(GlyphId::from(1_u16), GlyphId::from(2_u16));

        let subset_glyph = SubsetGlyph::new(&glyph, &plan);
        assert_eq!(subset_glyph.len(), 20);
        let mut s = Serializer::new(1024).unwrap();
        subset_glyph.serialize(&mut s, &plan).unwrap();
        assert_eq!(
            s.copy_bytes(),
            [
                0xff, 0xff, 0x2, 0x26, 0x0, 0x7d, 0x3, 0x20, 0x0, 0xc8, 0x0, 0x46, 0x0, 0x2, 0x32,
                0x32, 0x7f, 0xff, 0x60, 0x0
            ]
        );
    }

    #[test]
    fn test_subset_composite_glyph_set_overlaps_flag() {
        let mut plan = Plan {
            subset_flags: SubsetFlags::SUBSET_FLAGS_SET_OVERLAPS_FLAG,
            ..Default::default()
        };
        let font = FontRef::new(font_test_data::GLYF_COMPONENTS).unwrap();

        let loca = font.loca(None).unwrap();
        let glyf = font.glyf().unwrap();
        let glyph = loca
            .get(GlyphId::from(4_u16), &glyf)
            .and_then(|g| g.into_glyph())
            .unwrap();
        plan.glyph_map
            .insert(GlyphId::from(1_u16), GlyphId::from(2_u16));

        let subset_glyph = SubsetGlyph::new(&glyph, &plan);
        assert_eq!(subset_glyph.len(), 20);
        let mut s = Serializer::new(1024).unwrap();
        subset_glyph.serialize(&mut s, &plan).unwrap();
        // Flag at offset 10..12 is changed from 0x0046 to 0x0446 (OVERLAP_COMPOUND = 0x0400)
        assert_eq!(
            s.copy_bytes(),
            [
                0xff, 0xff, 0x2, 0x26, 0x0, 0x7d, 0x3, 0x20, 0x0, 0xc8, 0x4, 0x46, 0x0, 0x2, 0x32,
                0x32, 0x7f, 0xff, 0x60, 0x0
            ]
        );
    }

    #[test]
    fn test_subset_composite_glyph_drop_hints() {
        use read_fonts::{FontData, FontRead};

        // Composite glyph with WE_HAVE_INSTRUCTIONS (0x0100) and 2 bytes instructions:
        let raw = [
            0xff, 0xff, // numberOfContours = -1
            0x00, 0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x64, // bbox (8 bytes)
            0x01, 0x01, // flags = ARG_1_AND_2_ARE_WORDS | WE_HAVE_INSTRUCTIONS
            0x00, 0x01, // component gid = 1
            0x00, 0x00, 0x00, 0x00, // args (4 bytes)
            0x00, 0x02, // num_instructions = 2
            0xaa, 0xbb, // instructions (2 bytes)
            0x00, 0x00, // padding (2 bytes)
        ];

        let comp = CompositeGlyph::read(FontData::new(&raw)).unwrap();
        let glyph = Glyph::Composite(comp);

        let mut plan = Plan::default();
        plan.glyph_map
            .insert(GlyphId::from(1_u16), GlyphId::from(5_u16));

        // When hinting is retained, instructions are kept and padding is trimmed:
        let subset_retained = SubsetGlyph::new(&glyph, &plan);
        assert_eq!(subset_retained.len(), 22);
        let mut s = Serializer::new(1024).unwrap();
        subset_retained.serialize(&mut s, &plan).unwrap();
        assert_eq!(
            s.copy_bytes(),
            [
                0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x64, 0x01,
                0x01, // WE_HAVE_INSTRUCTIONS retained
                0x00, 0x05, // remapped gid = 5
                0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xaa, 0xbb,
            ]
        );

        // When SUBSET_FLAGS_NO_HINTING is set, instructions are dropped and flag cleared:
        plan.subset_flags = SubsetFlags::SUBSET_FLAGS_NO_HINTING;
        let subset_dropped = SubsetGlyph::new(&glyph, &plan);
        assert_eq!(subset_dropped.len(), 18);
        let mut s = Serializer::new(1024).unwrap();
        subset_dropped.serialize(&mut s, &plan).unwrap();
        assert_eq!(
            s.copy_bytes(),
            [
                0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x64, 0x00,
                0x01, // WE_HAVE_INSTRUCTIONS cleared
                0x00, 0x05, // remapped gid = 5
                0x00, 0x00, 0x00, 0x00,
            ]
        );
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/491068d61dda1afbba60f7878a5c79b9897fb5da>
    #[test]
    fn test_subset_glyf_rejects_unmapped_composite_component() {
        use crate::{subset_font, IntSet};
        use font_test_data::bebuffer::BeBuffer;

        // Direct check: omitting a component from glyph_map fails serialization
        // instead of turning the composite glyph into an empty glyph.
        let fixture = FontRef::new(font_test_data::GLYF_COMPONENTS).unwrap();
        let glyph = fixture
            .loca(None)
            .unwrap()
            .get(GlyphId::from(4_u16), &fixture.glyf().unwrap())
            .and_then(|g| g.into_glyph())
            .unwrap();
        let plan = Plan::default();
        let subset_glyph = SubsetGlyph::new(&glyph, &plan);
        assert!(subset_glyph.len() > 0);
        let mut s = Serializer::new(1024).unwrap();
        assert!(matches!(
            subset_glyph.serialize(&mut s, &plan),
            Err(SubsetTableError(tag)) if tag == Glyf::TAG
        ));

        // End-to-end checks: hitting either the nesting limit (deep chain) or
        // the composite operation limit (wide fan-out whose last child is a
        // depth-2 composite) retains a composite with an unmapped component and
        // fails glyf.
        let mut head = fixture.head().unwrap().offset_data().as_bytes().to_vec();
        head[50..52].copy_from_slice(&1_i16.to_be_bytes()); // long loca
        let push_composite = |glyf: &mut Vec<u8>, components: &[u16]| {
            glyf.extend_from_slice(&(-1_i16).to_be_bytes());
            glyf.extend_from_slice(&[0_u8; 8]);
            for (idx, &comp) in components.iter().enumerate() {
                let mut flags = CompositeGlyphFlags::ARGS_ARE_XY_VALUES;
                if idx + 1 < components.len() {
                    flags |= CompositeGlyphFlags::MORE_COMPONENTS;
                }
                glyf.extend_from_slice(&flags.bits().to_be_bytes());
                glyf.extend_from_slice(&comp.to_be_bytes());
                glyf.extend_from_slice(&[0_u8; 2]);
            }
        };
        let subset_single = |num_glyphs: u16, glyf: Vec<u8>, loca: Vec<u8>, root: u16| {
            let maxp = BeBuffer::new().push(0x5000_u32).push(num_glyphs).to_vec();
            let mut builder = FontBuilder::new();
            builder.add_raw(Tag::new(b"maxp"), maxp);
            builder.add_raw(Head::TAG, head.clone());
            builder.add_raw(Glyf::TAG, glyf);
            builder.add_raw(Loca::TAG, loca);
            let bytes = builder.build();
            let font = FontRef::new(&bytes).unwrap();

            let mut gids = IntSet::empty();
            gids.insert(GlyphId::from(root));
            let plan = Plan::new(
                &gids,
                &IntSet::empty(),
                &font,
                SubsetFlags::SUBSET_FLAGS_DEFAULT,
                &IntSet::empty(),
                &IntSet::empty(),
                &IntSet::empty(),
                &IntSet::empty(),
                &IntSet::empty(),
            );
            subset_font(&font, &plan)
        };

        // Nesting limit (MAX_NESTING_LEVEL = 64; with .notdef + root the op budget is 128).
        for chain in [8_u16, 80] {
            let num_glyphs = chain + 1;
            let mut glyf = Vec::new();
            let mut loca = Vec::with_capacity((num_glyphs as usize + 1) * 4);
            for gid in 0..num_glyphs {
                loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
                if gid > 0 {
                    push_composite(&mut glyf, &[gid - 1]);
                }
            }
            loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
            let ret = subset_single(num_glyphs, glyf, loca, chain);
            if chain == 8 {
                assert!(ret.is_ok(), "chain={chain}: {ret:?}");
            } else {
                assert!(
                    matches!(ret, Err(SubsetTableError(tag)) if tag == Glyf::TAG),
                    "chain={chain}: {ret:?}"
                );
            }
        }

        // Operation limit (2 * 64 = 128 ops): root (gid 1) references `fanout`
        // depth-1 children, and the last child references an extra leaf (depth 2).
        for fanout in [8_u16, 130] {
            let last_child = fanout + 1;
            let leaf = last_child + 1;
            let num_glyphs = leaf + 1;
            let children: Vec<u16> = (2..=last_child).collect();
            let mut glyf = Vec::new();
            let mut loca = Vec::with_capacity((num_glyphs as usize + 1) * 4);
            for gid in 0..num_glyphs {
                loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
                if gid == 1 {
                    push_composite(&mut glyf, &children);
                } else if gid == last_child {
                    push_composite(&mut glyf, &[leaf]);
                }
            }
            loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
            let ret = subset_single(num_glyphs, glyf, loca, 1);
            if fanout == 8 {
                assert!(ret.is_ok(), "fanout={fanout}: {ret:?}");
            } else {
                assert!(
                    matches!(ret, Err(SubsetTableError(tag)) if tag == Glyf::TAG),
                    "fanout={fanout}: {ret:?}"
                );
            }
        }
    }
}
