//! CFF1 and CFF2 subsetters. Shared interpreter policies mirror HarfBuzz's
//! template parameters without exposing them as a public extension API.

mod charstring;
mod dict;
mod encoding;
mod source;
mod subset;

#[derive(Debug, Clone, Copy)]
pub(super) struct Error;
type Result<T> = std::result::Result<T, Error>;

use crate::{Plan, SubsetError};
use read_fonts::{
    collections::IntSet,
    types::{GlyphId, Tag},
    FontRef, TableProvider,
};

pub(crate) fn subset_data(
    font: &FontRef,
    plan: &Plan,
    cff2: bool,
) -> std::result::Result<Vec<u8>, SubsetError> {
    let tag = if cff2 {
        Tag::new(b"CFF2")
    } else {
        Tag::new(b"CFF ")
    };
    (|| {
        // CFF1 and CFF2 require .notdef at GID 0, matching HarfBuzz
        // (hb-subset-cff1.cc / hb-subset-cff2.cc).
        if plan.layout_ops_exceeded.contains(tag)
            || plan.num_output_glyphs == 0
            || plan.reverse_glyph_map.get(&GlyphId::NOTDEF) != Some(&GlyphId::NOTDEF)
        {
            return Err(Error);
        }
        let data = font.data_for_tag(tag).ok_or(Error)?;
        let source = source::Source::new(data.as_bytes())?;
        let mut budget = subset::Budget::new(data.as_bytes());
        if cff2 {
            let programs = subset::programs::<source::Cff2>(&source, plan, &mut budget)?;
            subset::assemble::<source::Cff2>(&source, plan, programs, &mut budget)
        } else {
            let programs = subset::programs::<source::Cff1>(&source, plan, &mut budget)?;
            subset::assemble::<source::Cff1>(&source, plan, programs, &mut budget)
        }
    })()
    .map_err(|_| SubsetError::SubsetTableError(tag))
}

/// Returns `false` if CFF seac closure failed or ran out of budget, so the
/// caller can mark `CFF ` as failed in `plan.layout_ops_exceeded`.
pub(crate) fn closure(data: &[u8], glyphs: &mut IntSet<GlyphId>) -> bool {
    source::Source::new(data)
        .and_then(|source| subset::closure(&source, glyphs))
        .is_ok()
}

// Shared CFF / Type 2 opcode and number-encoding constants ported from
// HarfBuzz's `hb-cff-interp-common.hh`.
const OP_ESCAPE: u8 = 12;

// Number-encoding prefix bytes shared across modules.
const OP_SHORTINT: u8 = 28;
const OP_ONE_BYTE_INT_FIRST: u8 = 32;
const OP_ONE_BYTE_INT_LAST: u8 = 246;
const OP_TWO_BYTE_POS_INT0: u8 = 247;
const OP_TWO_BYTE_POS_INT3: u8 = 250;
const OP_TWO_BYTE_NEG_INT0: u8 = 251;
const OP_TWO_BYTE_NEG_INT3: u8 = 254;
const OP_FIXED_CS: u8 = 255;

// Two-byte escape operator base (`12 <byte2>` -> `OP_ESC_BASE | byte2`).
const OP_ESC_BASE: u16 = 256;
const fn make_op_esc(byte2: u8) -> u16 {
    OP_ESC_BASE | byte2 as u16
}

// DICT operators shared across modules (`u16` to match `encoding::op` and
// HarfBuzz's `op_code_t`).
const OP_PRIVATE: u16 = 18;
const OP_SUBRS: u16 = 19;
const OP_VSINDEX_DICT: u16 = 22;
const OP_FD_ARRAY: u16 = make_op_esc(36);

// CharString operators shared across modules (`u16` to match `encoding::op`
// and HarfBuzz's `op_code_t`).
const OP_CALLSUBR: u16 = 10;
const OP_ENDCHAR: u16 = 14;
const OP_CALLGSUBR: u16 = 29;

// A glyph's own endchar must be its final byte for this precheck to find it.
// Unreachable trailing bytes can hide seac when no subroutine ends the glyph.
fn charstring_may_end_in_seac(data: &[u8], subrs_may_end_in_seac: bool) -> bool {
    // When a source subroutine might terminate the glyph with endchar, interpret
    // possible calls even without a final endchar in the glyph, including calls
    // with unreachable trailing bytes. Call bytes might occur inside an operand
    // or mask, but treating those cases as possible calls is safe.
    if subrs_may_end_in_seac
        && data
            .iter()
            .any(|&byte| matches!(u16::from(byte), OP_CALLSUBR | OP_CALLGSUBR))
    {
        return true;
    }
    let Some((&end, body)) = data.split_last() else {
        return false;
    };
    if u16::from(end) != OP_ENDCHAR {
        return false;
    }
    let Some(&last) = body.last() else {
        return false;
    };
    let len = body.len();
    // Type 2 numbers are not self-synchronizing backwards. Interpret only
    // when a number encoding, or a call that can leave operands on the shared
    // stack, could immediately precede endchar.
    matches!(u16::from(last), OP_CALLSUBR | OP_CALLGSUBR)
        || matches!(last, OP_ONE_BYTE_INT_FIRST..=OP_ONE_BYTE_INT_LAST)
        // Escaped operators include stack-preserving operations such as the
        // deprecated dotsection. Without interpreting the program, their
        // result stack cannot be ruled out as seac operands.
        || (len >= 2 && body[len - 2] == OP_ESCAPE)
        || (len >= 2 && matches!(body[len - 2], OP_TWO_BYTE_POS_INT0..=OP_TWO_BYTE_NEG_INT3))
        || (len >= 3 && body[len - 3] == OP_SHORTINT)
        || (len >= 5 && body[len - 5] == OP_FIXED_CS)
}

#[cfg(test)]
mod tests {
    use super::charstring_may_end_in_seac;

    #[test]
    fn seac_precheck_accepts_only_possible_trailing_operands() {
        for data in [
            &[139, 14][..],
            &[247, 0, 14],
            &[28, 0, 0, 14],
            &[255, 0, 0, 0, 0, 14],
            &[10, 14],
            &[29, 14],
            &[32, 10],
            &[32, 10, 5],
            &[139, 139, 204, 247, 86, 12, 0, 14],
        ] {
            assert!(charstring_may_end_in_seac(data, true));
        }
        for data in [&[32, 10, 14][..], &[32, 29, 14]] {
            assert!(charstring_may_end_in_seac(data, false));
        }
        for data in [&[][..], &[14], &[139, 11], &[5, 14], &[247, 14]] {
            assert!(!charstring_may_end_in_seac(data, true));
        }
        assert!(!charstring_may_end_in_seac(&[32, 10], false));
    }
}
