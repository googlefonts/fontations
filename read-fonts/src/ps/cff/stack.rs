//! Operand stack for CFF/CFF2 parsing.

use super::blend::ActiveRegion;
use crate::model::Error;
use types::Fixed;

/// Maximum size of the operand stack.
///
/// "Operators in Top DICT, Font DICTs, Private DICTs and CharStrings may be
/// preceded by up to a maximum of 513 operands."
///
/// <https://learn.microsoft.com/en-us/typography/opentype/spec/cff2#table-9-top-dict-operator-entries>
const MAX_STACK: usize = 513;

/// Operand stack for DICTs and charstrings.
///
/// The operand stack can contain either 32-bit integers or 16.16 fixed point
/// values. The type is known when pushing to the stack and the expected type
/// is also known (based on the operator) when reading from the stack, so the
/// conversion is performed on demand at read time.
///
/// Storing the entries as an enum would require 8 bytes each and since these
/// objects are created on the _stack_, we reduce the required size by storing
/// the entries in parallel arrays holding the raw 32-bit value and a flag that
/// tracks which values are fixed point.
pub struct Stack {
    values: [i32; MAX_STACK],
    value_is_fixed: [bool; MAX_STACK],
    top: usize,
}

/// Parses an integer of one, two or three bytes.
#[inline(always)]
fn parse_short_int(bytes: &[u8]) -> Option<(i32, usize)> {
    Some(match *bytes {
        [b0 @ 32..=246, ..] => (b0 as i32 - 139, 1),
        [b0 @ 247..=250, b1, ..] => ((b0 as i32 - 247) * 256 + b1 as i32 + 108, 2),
        [b0 @ 251..=254, b1, ..] => (-(b0 as i32 - 251) * 256 - b1 as i32 - 108, 2),
        [28, b1, b2, ..] => (i16::from_be_bytes([b1, b2]) as i32, 3),
        _ => return None,
    })
}

impl Stack {
    pub fn new() -> Self {
        Self {
            values: [0; MAX_STACK],
            value_is_fixed: [false; MAX_STACK],
            top: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.top == 0
    }

    pub fn len(&self) -> usize {
        self.top
    }

    /// Returns true if the number of elements on the stack is odd.
    ///
    /// Used for processing some charstring operators where an odd
    /// count represents the presence of the glyph advance width at the
    /// bottom of the stack.
    pub fn len_is_odd(&self) -> bool {
        self.top & 1 != 0
    }

    pub fn clear(&mut self) {
        self.top = 0;
    }

    /// Swaps the top two elements.
    pub(crate) fn exch(&mut self) -> Result<(), Error> {
        if self.top < 2 {
            return Err(Error::InvalidOperation);
        }
        let a = self.top - 1;
        let b = a - 1;
        self.values.swap(a, b);
        self.value_is_fixed.swap(a, b);
        Ok(())
    }

    pub fn push(&mut self, number: impl Into<Number>) -> Result<(), Error> {
        match number.into() {
            Number::I32(value) => self.push_impl(value, false),
            Number::Fixed(value) => self.push_impl(value.to_bits(), true),
        }
    }

    /// Pushes the integers that `charstring` begins with, and returns the
    /// number of bytes they take.
    ///
    /// This takes the integers of one, two and three bytes. It ends at any
    /// other byte, at an integer that is cut short, and when the stack is
    /// full, leaving each of those to the caller.
    ///
    /// See "3.2 Charstring Number Encoding" <https://adobe-type-tools.github.io/font-tech-notes/pdfs/5177.Type2.pdf#page=12>
    //
    // Not inlined: the evaluator calls this at the top of its loop, and
    // with this loop merged into that one, a build with `panic = "abort"`
    // executes more instructions for the same charstrings.
    #[inline(never)]
    pub(crate) fn push_ints(&mut self, charstring: &[u8]) -> usize {
        let mut top = self.top;
        let mut pos = 0;
        while top < Self::MANY_INTS {
            let Some((value, len)) = parse_short_int(&charstring[pos..]) else {
                self.top = top;
                return pos;
            };
            self.values[top] = value;
            self.value_is_fixed[top] = false;
            top += 1;
            pos += len;
        }
        self.top = top;
        self.push_many_ints(charstring, pos)
    }

    /// The depth of the stack from which on [`push_ints`](Self::push_ints)
    /// looks for runs of single bytes. Operators other than blends of many
    /// regions seldom have as many operands, so most fonts do not pay for it.
    const MANY_INTS: usize = 32;

    /// Continues [`push_ints`](Self::push_ints) on a deep stack.
    ///
    /// In a font with many regions, most integers are deltas, and most of
    /// those take a single byte, so runs of these are taken eight at a time.
    #[inline(never)]
    fn push_many_ints(&mut self, charstring: &[u8], mut pos: usize) -> usize {
        let mut top = self.top;
        // After a failure, there is no use in trying again before the byte
        // that is in the way.
        let mut try_chunk = true;
        while top < MAX_STACK {
            if try_chunk {
                if let Some(chunk) = charstring[pos..].first_chunk() {
                    if self.set_single_byte_ints(top, chunk) {
                        top += chunk.len();
                        pos += chunk.len();
                        continue;
                    }
                }
            }
            let Some((value, len)) = parse_short_int(&charstring[pos..]) else {
                break;
            };
            self.values[top] = value;
            self.value_is_fixed[top] = false;
            top += 1;
            pos += len;
            try_chunk = len != 1;
        }
        self.top = top;
        pos
    }

    /// Sets the elements from `index` on to the integers in `bytes` if each of
    /// them takes a single byte and there is room for all.
    #[inline(always)]
    fn set_single_byte_ints(&mut self, index: usize, bytes: &[u8; 8]) -> bool {
        let (Some(values), Some(is_fixed)) = (
            self.values[index..].first_chunk_mut::<8>(),
            self.value_is_fixed[index..].first_chunk_mut::<8>(),
        ) else {
            return false;
        };
        // Without a branch for each byte, to let the compiler use vectors
        if !bytes
            .iter()
            .fold(true, |all, b0| all & (32..=246).contains(b0))
        {
            return false;
        }
        for (value, b0) in values.iter_mut().zip(bytes) {
            *value = *b0 as i32 - 139;
        }
        *is_fixed = [false; 8];
        true
    }

    /// Sets the element at `index` to the given `number`.
    pub fn set(&mut self, index: usize, number: impl Into<Number>) -> Result<(), Error> {
        if index >= self.top {
            return Err(Error::LimitExceeded);
        }
        match number.into() {
            Number::I32(value) => {
                self.value_is_fixed[index] = false;
                self.values[index] = value;
            }
            Number::Fixed(value) => {
                self.value_is_fixed[index] = true;
                self.values[index] = value.to_bits();
            }
        }
        Ok(())
    }

    /// Drops `n` elements from the top of the stack.
    ///
    /// If `n` is greater than the length of the stack, this simply acts as
    /// a clear operation.
    pub fn drop(&mut self, n: usize) {
        self.top = self.top.saturating_sub(n);
    }

    /// Returns the 32-bit integer at the given index on the stack.
    ///
    /// Will return an error if the value at that index was not pushed as an
    /// integer.
    pub fn get_i32(&self, index: usize) -> Result<i32, Error> {
        // FreeType just returns 0 for OOB access
        // <https://gitlab.freedesktop.org/freetype/freetype/-/blob/80a507a6b8e3d2906ad2c8ba69329bd2fb2a85ef/src/psaux/psstack.c#L143>
        let Some(value) = self.values.get(index).copied() else {
            return Ok(0);
        };
        if self.value_is_fixed[index] {
            // FreeType returns an error here rather than converting
            // <https://gitlab.freedesktop.org/freetype/freetype/-/blob/80a507a6b8e3d2906ad2c8ba69329bd2fb2a85ef/src/psaux/psstack.c#L145>
            Err(Error::InvalidOperation)
        } else {
            Ok(value)
        }
    }

    /// Returns the 16.16 fixed point value at the given index on the stack.
    ///
    /// If the value was pushed as an integer, it will be automatically
    /// converted to 16.16 fixed point.
    pub fn get_fixed(&self, index: usize) -> Result<Fixed, Error> {
        // FreeType just returns 0 for OOB access
        // <https://gitlab.freedesktop.org/freetype/freetype/-/blob/80a507a6b8e3d2906ad2c8ba69329bd2fb2a85ef/src/psaux/psstack.c#L193>
        let Some(value) = self.values.get(index).copied() else {
            return Ok(Fixed::ZERO);
        };
        Ok(if self.value_is_fixed[index] {
            Fixed::from_bits(value)
        } else {
            Fixed::from_i32(value)
        })
    }

    /// Pops a 32-bit integer from the top of stack.
    ///
    /// Will return an error if the top value on the stack was not pushed as an
    /// integer.
    pub fn pop_i32(&mut self) -> Result<i32, Error> {
        let i = self.pop()?;
        self.get_i32(i)
    }

    /// Pops a 16.16 fixed point value from the top of the stack.
    ///
    /// If the value was pushed as an integer, it will be automatically
    /// converted to 16.16 fixed point.
    pub fn pop_fixed(&mut self) -> Result<Fixed, Error> {
        let i = self.pop()?;
        self.get_fixed(i)
    }

    /// Returns an iterator yielding all elements on the stack
    /// as 16.16 fixed point values.
    ///
    /// Used to read array style DICT entries such as blue values,
    /// font matrix and font bounding box.
    pub fn fixed_values(&self) -> impl Iterator<Item = Fixed> + '_ {
        self.values[..self.top]
            .iter()
            .zip(&self.value_is_fixed)
            .map(|(value, is_real)| {
                if *is_real {
                    Fixed::from_bits(*value)
                } else {
                    Fixed::from_i32(*value)
                }
            })
    }

    /// Returns an array of `N` 16.16 fixed point values starting at
    /// `first_index`.
    pub fn fixed_array<const N: usize>(&self, first_index: usize) -> Result<[Fixed; N], Error> {
        let mut result = [Fixed::ZERO; N];
        let end = first_index + N;
        // FreeType doesn't have an equivalent to this function but always
        // returns 0 on failure so we take the maximum valid range and
        // pad the remainder with zeros
        let range = first_index.min(self.top)..end.min(self.top);
        for ((src, is_fixed), dest) in self.values[range.clone()]
            .iter()
            .zip(&self.value_is_fixed[range])
            .zip(&mut result)
        {
            let value = if *is_fixed {
                Fixed::from_bits(*src)
            } else {
                Fixed::from_i32(*src)
            };
            *dest = value;
        }
        Ok(result)
    }

    /// Apply a prefix sum to decode delta-encoded numbers.
    ///
    /// "The second and subsequent numbers in a delta are encoded as the
    /// difference between successive values."
    ///
    /// Roughly equivalent to the FreeType logic at
    /// <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/cff/cffparse.c#L1431>
    ///
    /// See <https://learn.microsoft.com/en-us/typography/opentype/spec/cff2#table-6-operand-types>
    pub fn apply_delta_prefix_sum(&mut self) {
        if self.top > 1 {
            let mut sum = Fixed::ZERO;
            for (value, is_fixed) in self.values[..self.top]
                .iter_mut()
                .zip(&mut self.value_is_fixed)
            {
                let fixed_value = if *is_fixed {
                    Fixed::from_bits(*value)
                } else {
                    Fixed::from_i32(*value)
                };
                // See <https://github.com/googlefonts/fontations/issues/1193>
                // The "DIN Alternate" font contains incorrect blue values
                // that cause an overflow in this computation. FreeType does
                // not use checked arithmetic so we need to explicitly use
                // wrapping behavior to produce matching outlines.
                sum = sum.wrapping_add(fixed_value);
                *value = sum.to_bits();
                *is_fixed = true;
            }
        }
    }

    /// Apply the `blend` operator, for variation data with `region_count`
    /// regions.
    ///
    /// `active_regions` gives those with a non-zero scalar, in order. It is
    /// called if the operands are valid and there is a value to blend.
    ///
    /// See <https://learn.microsoft.com/en-us/typography/opentype/spec/cff2charstr#syntax-for-font-variations-support-operators>
    #[inline(never)]
    pub(crate) fn apply_blend<'a>(
        &mut self,
        region_count: usize,
        active_regions: impl FnOnce() -> Result<&'a [ActiveRegion], Error>,
    ) -> Result<(), Error> {
        // When the blend operator is invoked, the stack will contain a set
        // of target values, followed by sets of deltas for those values for
        // each variation region, followed by the count of target values.
        //
        // For example, if we're blending two target values across three
        // variation regions, the stack would be setup as follows (parentheses
        // added to signify grouping of deltas):
        //
        // value_0 value_1 (delta_0_0 delta_0_1 delta_0_2) (delta_1_0 delta_1_1 delta_1_2) 2
        //
        // where delta_i_j represents the delta for value i and region j.
        //
        // We compute the scalars for each region, multiply them by the
        // associated deltas and add the result to the respective target value.
        // Then the stack is popped so only the final target values remain.
        let target_value_count = self.pop_i32()? as usize;
        if target_value_count > self.top {
            return Err(Error::InvalidOperation);
        }
        // We expect at least `target_value_count * (region_count + 1)`
        // elements on the stack.
        let operand_count = target_value_count * (region_count + 1);
        if self.len() < operand_count {
            return Err(Error::InvalidOperation);
        }
        // The stack may contain more elements than necessary, so keep track of
        // our active range.
        let start = self.len() - operand_count;
        let end = start + operand_count;
        let (values, deltas) = self.values[start..end].split_at_mut(target_value_count);
        let (values_fixed, deltas_fixed) =
            self.value_is_fixed[start..end].split_at_mut(target_value_count);
        let to_fixed = |value: i32, is_fixed: bool| {
            if is_fixed {
                Fixed::from_bits(value)
            } else {
                Fixed::from_i32(value)
            }
        };
        // Each value takes the deltas of the regions with a non-zero scalar.
        // Those are known up front, so the deltas of the other regions are
        // never looked at.
        let active_regions = if target_value_count != 0 {
            active_regions()?
        } else {
            &[]
        };
        if active_regions.len() == region_count && region_count != 0 {
            // Every region counts, as is usual in a font with few axes, so
            // the deltas of a value are taken as they come.
            let deltas = deltas
                .chunks_exact(region_count)
                .zip(deltas_fixed.chunks_exact(region_count));
            for ((value, is_fixed), (deltas, deltas_fixed)) in
                values.iter_mut().zip(values_fixed).zip(deltas)
            {
                let mut sum = to_fixed(*value, *is_fixed);
                for ((delta, delta_is_fixed), region) in
                    deltas.iter().zip(deltas_fixed).zip(active_regions)
                {
                    sum = sum.wrapping_add(to_fixed(*delta, *delta_is_fixed) * region.scalar);
                }
                *value = sum.to_bits();
                *is_fixed = true;
            }
            self.top = start + target_value_count;
            return Ok(());
        }
        for (value_ix, (value, is_fixed)) in values.iter_mut().zip(values_fixed).enumerate() {
            let first_delta = region_count * value_ix;
            let mut sum = to_fixed(*value, *is_fixed);
            for region in active_regions {
                let delta_ix = first_delta + region.index as usize;
                let delta = to_fixed(deltas[delta_ix], deltas_fixed[delta_ix]);
                sum = sum.wrapping_add(delta * region.scalar);
            }
            *value = sum.to_bits();
            *is_fixed = true;
        }
        self.top = start + target_value_count;
        Ok(())
    }

    /// Rotates the top `count` values by `shift` places, toward the top.
    ///
    /// A count below two leaves the stack alone, as does a shift that is a
    /// whole number of turns. A count the stack cannot supply is an error.
    pub(crate) fn roll(&mut self, count: i32, shift: i32) -> Result<(), Error> {
        if count < 2 {
            return Ok(());
        }
        let count = count as usize;
        if count > self.top {
            return Err(Error::InvalidOperation);
        }
        let offset = self.top - count;
        let n = count as i32;
        // A Type 1 charstring can push i32::MIN, which has no positive
        // counterpart, so negate it the way FreeType's arithmetic does.
        let shift = if shift < 0 {
            -(shift.wrapping_neg() % n)
        } else {
            shift % n
        };
        if shift == 0 {
            return Ok(());
        }
        // Two temporaries suffice: carry one value while its place is filled
        // by the last, walking the cycle the shift describes.
        let (mut start_idx, mut idx) = (-1i32, -1i32);
        let mut last = (0i32, false);
        for _ in 0..count {
            if start_idx == idx {
                start_idx += 1;
                idx = start_idx;
                let u = offset + idx as usize;
                last = (self.values[u], self.value_is_fixed[u]);
            }
            idx += shift;
            if idx >= n {
                idx -= n;
            } else if idx < 0 {
                idx += n;
            }
            let u = offset + idx as usize;
            let tmp = (self.values[u], self.value_is_fixed[u]);
            self.values[u] = last.0;
            self.value_is_fixed[u] = last.1;
            last = tmp;
        }
        Ok(())
    }

    /// Pops the top two elements from the stack and pushes the quotient.
    ///
    /// Implements special behavior for Type1 fonts to handle the case of
    /// integers greater than 32k per FreeType.
    pub(crate) fn div(&mut self, is_type1: bool) -> Result<(), Error> {
        let b_idx = self.pop()?;
        let a_idx = self.pop()?;
        let (a, b) = if self.value_is_fixed[a_idx] {
            (self.get_fixed(a_idx)?, self.get_fixed(b_idx)?)
        } else {
            // In type1 fonts, we can end up with an integer greater than
            // 32k. In this case, FT just reinterprets both as fixed point
            // and divides: <https://gitlab.freedesktop.org/freetype/freetype/-/blob/80a507a6b8e3d2906ad2c8ba69329bd2fb2a85ef/src/psaux/psintrp.c#L1594>
            let a = self.get_i32(a_idx)?;
            if is_type1 && !(-32000..=32000).contains(&a) {
                (Fixed::from_bits(a), Fixed::from_bits(self.get_i32(b_idx)?))
            } else {
                (self.get_fixed(a_idx)?, self.get_fixed(b_idx)?)
            }
        };
        self.push(a / b)
    }

    fn push_impl(&mut self, value: i32, is_fixed: bool) -> Result<(), Error> {
        if self.top == MAX_STACK {
            return Err(Error::LimitExceeded);
        }
        self.values[self.top] = value;
        self.value_is_fixed[self.top] = is_fixed;
        self.top += 1;
        Ok(())
    }

    fn pop(&mut self) -> Result<usize, Error> {
        if self.top > 0 {
            self.top -= 1;
            Ok(self.top)
        } else {
            Ok(0)
        }
    }
}

impl Default for Stack {
    fn default() -> Self {
        Self::new()
    }
}

/// Either a signed 32-bit integer or a 16.16 fixed point number.
///
/// This represents the CFF "number" operand type.
/// See "Table 6 Operand Types" at <https://adobe-type-tools.github.io/font-tech-notes/pdfs/5176.CFF.pdf>
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Number {
    I32(i32),
    Fixed(Fixed),
}

impl From<i32> for Number {
    fn from(value: i32) -> Self {
        Self::I32(value)
    }
}

impl From<Fixed> for Number {
    fn from(value: Fixed) -> Self {
        Self::Fixed(value)
    }
}

impl std::fmt::Display for Number {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::I32(value) => value.fmt(f),
            Self::Fixed(value) => value.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::blend::{BlendState, Blender};
    use super::*;
    use crate::{tables::variations::ItemVariationStore, FontData, FontRead};
    use types::{F2Dot14, Fixed};

    #[test]
    fn push_pop() {
        let mut stack = Stack::new();
        stack.push(20).unwrap();
        stack.push(Fixed::from_f64(42.42)).unwrap();
        assert!(!stack.len_is_odd());
        assert_eq!(stack.len(), 2);
        assert_eq!(stack.pop_fixed().unwrap(), Fixed::from_f64(42.42));
        assert_eq!(stack.pop_i32().unwrap(), 20);
    }

    #[test]
    fn push_fixed_pop_i32() {
        let mut stack = Stack::new();
        stack.push(Fixed::from_f64(42.42)).unwrap();
        assert!(stack.pop_i32().is_err());
    }

    #[test]
    fn push_i32_pop_fixed() {
        let mut stack = Stack::new();
        stack.push(123).unwrap();
        assert_eq!(stack.pop_fixed().unwrap(), Fixed::from_f64(123.0));
    }

    #[test]
    fn delta_prefix_sum() {
        let mut stack = Stack::new();
        stack.push(Fixed::from_f64(1.5)).unwrap();
        stack.push(42).unwrap();
        stack.push(Fixed::from_f64(4.2)).unwrap();
        stack.apply_delta_prefix_sum();
        assert!(stack.len_is_odd());
        let values: Vec<_> = stack.fixed_values().collect();
        let expected = &[
            Fixed::from_f64(1.5),
            Fixed::from_f64(43.5),
            Fixed::from_f64(47.69999694824219),
        ];
        assert_eq!(&values, expected);
    }

    #[test]
    fn blend() {
        let ivs_data = &font_test_data::cff2::EXAMPLE[18..];
        let ivs = ItemVariationStore::read(FontData::new(ivs_data)).unwrap();
        // This coordinate will generate scalars [0.5, 0.5]
        let coords = &[F2Dot14::from_f32(-0.75)];
        let mut blender = Blender::new(Some(BlendState::new(ivs, coords, 0).unwrap()));
        let mut stack = Stack::new();
        // Push our target values
        stack.push(10).unwrap();
        stack.push(20).unwrap();
        // Push deltas for 2 regions for the first value
        stack.push(4).unwrap();
        stack.push(-8).unwrap();
        // Push deltas for 2 regions for the second value
        stack.push(-60).unwrap();
        stack.push(2).unwrap();
        // Push target value count
        stack.push(2).unwrap();
        blender.blend(&mut stack).unwrap();
        let result: Vec<_> = stack.fixed_values().collect();
        // Expected values:
        // 0: 10 + (4 * 0.5) + (-8 * 0.5) = 8
        // 1: 20 + (-60 * 0.5) + (2 * 0.5) = -9
        let expected = &[Fixed::from_f64(8.0), Fixed::from_f64(-9.0)];
        assert_eq!(&result, expected);
    }

    /// Blender for the example store, which has two regions.
    fn example_blender(coords: &[F2Dot14]) -> Blender<'_> {
        let ivs_data = &font_test_data::cff2::EXAMPLE[18..];
        let ivs = ItemVariationStore::read(FontData::new(ivs_data)).unwrap();
        Blender::new(Some(BlendState::new(ivs, coords, 0).unwrap()))
    }

    #[test]
    fn blend_skips_regions_without_effect() {
        // These coordinates generate scalars [0.5, 0] and [0, 1], so each
        // takes the deltas of one region only.
        // Expected values:
        // 0: 10 + (4 * 0.5) = 12, then 10 + (-8 * 1) = 2
        // 1: 20 + (-60 * 0.5) = -10, then 20 + (2 * 1) = 22
        for (coord, expected) in [(-0.25, [12.0, -10.0]), (-1.0, [2.0, 22.0])] {
            let coords = &[F2Dot14::from_f32(coord)];
            let mut blender = example_blender(coords);
            let mut stack = Stack::new();
            // An operand that the blend leaves alone
            stack.push(77).unwrap();
            for operand in [10, 20, 4, -8, -60, 2, 2] {
                stack.push(operand).unwrap();
            }
            blender.blend(&mut stack).unwrap();
            let result: Vec<_> = stack.fixed_values().collect();
            let expected = [77.0, expected[0], expected[1]].map(Fixed::from_f64);
            assert_eq!(result, expected);
            assert_eq!(stack.get_i32(0).unwrap(), 77);
        }
    }

    #[test]
    fn blend_weighs_each_delta_by_its_region() {
        // This coordinate will generate scalars [0.75, 0.25], so every
        // region counts and each has its own weight.
        // Expected values:
        // 0: 10 + (4 * 0.75) + (-8 * 0.25) = 11
        // 1: 20 + (-60 * 0.75) + (2 * 0.25) = -24.5
        let coords = &[F2Dot14::from_f32(-0.625)];
        let mut blender = example_blender(coords);
        let mut stack = Stack::new();
        // An operand that the blend leaves alone
        stack.push(77).unwrap();
        for operand in [10, 20, 4, -8, -60, 2, 2] {
            stack.push(operand).unwrap();
        }
        blender.blend(&mut stack).unwrap();
        let result: Vec<_> = stack.fixed_values().collect();
        assert_eq!(result, [77.0, 11.0, -24.5].map(Fixed::from_f64));
        assert_eq!(stack.get_i32(0).unwrap(), 77);
    }

    #[test]
    fn blend_mixes_integers_and_fixed() {
        // This coordinate will generate scalars [0.5, 0.5]
        let coords = &[F2Dot14::from_f32(-0.75)];
        let mut blender = example_blender(coords);
        let mut stack = Stack::new();
        // Target values
        stack.push(Fixed::from_f64(1.5)).unwrap();
        stack.push(3).unwrap();
        // Deltas for the first value, then for the second
        stack.push(Fixed::from_f64(0.25)).unwrap();
        stack.push(2).unwrap();
        stack.push(-1).unwrap();
        stack.push(Fixed::from_f64(0.5)).unwrap();
        stack.push(2).unwrap();
        blender.blend(&mut stack).unwrap();
        // Expected values:
        // 0: 1.5 + (0.25 * 0.5) + (2 * 0.5) = 2.625
        // 1: 3 + (-1 * 0.5) + (0.5 * 0.5) = 2.75
        let result: Vec<_> = stack.fixed_values().collect();
        assert_eq!(result, [2.625, 2.75].map(Fixed::from_f64));
        // Blended values are fixed point, whatever they were
        assert!(stack.get_i32(1).is_err());
    }

    #[test]
    fn blend_of_no_values() {
        let coords = &[F2Dot14::from_f32(-0.75)];
        let mut blender = example_blender(coords);
        let mut stack = Stack::new();
        stack.push(5).unwrap();
        stack.push(0).unwrap();
        blender.blend(&mut stack).unwrap();
        assert_eq!(stack.len(), 1);
        assert_eq!(stack.get_i32(0).unwrap(), 5);
    }

    #[test]
    fn blend_without_enough_operands() {
        let coords = &[F2Dot14::from_f32(-0.75)];
        let mut blender = example_blender(coords);
        let mut stack = Stack::new();
        // One value needs a delta for each of the two regions
        for operand in [10, 4, 1] {
            stack.push(operand).unwrap();
        }
        assert!(matches!(
            blender.blend(&mut stack),
            Err(Error::InvalidOperation)
        ));
        // More values than operands
        stack.clear();
        stack.push(3).unwrap();
        assert!(blender.blend(&mut stack).is_err());
    }

    #[test]
    fn push_ints() {
        let mut stack = Stack::new();
        #[rustfmt::skip]
        let charstring = [
            32, 139, 246, // -107, 0, 107
            247, 0, 250, 255, // 108, 1131
            251, 0, 254, 255, // -108, -1131
            28, 0x80, 0x00, 28, 0x7F, 0xFF, 28, 0xFF, 0xFF, // -32768, 32767, -1
            21, 139, // an operator, then more
        ];
        assert_eq!(stack.push_ints(&charstring), charstring.len() - 2);
        let expected = [-107, 0, 107, 108, 1131, -108, -1131, -32768, 32767, -1];
        assert_eq!(stack.len(), expected.len());
        for (i, value) in expected.iter().enumerate() {
            assert_eq!(stack.get_i32(i).unwrap(), *value);
        }
        // Nothing to take at an operator, at a 16.16 number, or at the end
        for rest in [&[21u8, 139][..], &[255, 0, 1, 0, 0], &[]] {
            assert_eq!(stack.push_ints(rest), 0);
        }
        assert_eq!(stack.len(), expected.len());
    }

    #[test]
    fn push_ints_agrees_with_parse_int() {
        use crate::ps::num::parse_int;
        // Each integer is followed by an operator
        let check = |charstring: &[u8]| {
            let mut cursor = FontData::new(&charstring[1..]).cursor();
            let expected = parse_int(&mut cursor, charstring[0]).unwrap();
            let mut stack = Stack::new();
            assert_eq!(stack.push_ints(charstring), charstring.len() - 1);
            assert_eq!(stack.len(), 1);
            assert_eq!(stack.get_i32(0).unwrap(), expected, "{charstring:?}");
        };
        for b0 in 32..=246 {
            check(&[b0, 21]);
        }
        for b0 in 247..=254 {
            for b1 in 0..=255 {
                check(&[b0, b1, 21]);
            }
        }
        for b1 in 0..=255 {
            for b2 in [0, 1, 127, 128, 255] {
                check(&[28, b1, b2, 21]);
            }
        }
    }

    #[test]
    fn push_ints_stops_at_cut_integer() {
        for (charstring, taken, len) in [
            (&[139u8, 247][..], 1, 1),
            (&[139, 251], 1, 1),
            (&[139, 28], 1, 1),
            (&[139, 28, 1], 1, 1),
            (&[247], 0, 0),
            (&[28, 1], 0, 0),
        ] {
            let mut stack = Stack::new();
            assert_eq!(stack.push_ints(charstring), taken);
            assert_eq!(stack.len(), len);
        }
    }

    #[test]
    fn push_ints_takes_runs_of_single_bytes() {
        // Runs of all lengths around the size of a chunk, with something else
        // at each place in them
        for len in 0..=20 {
            for place in 0..=len {
                for (other, value) in [(&[247u8, 5][..], Some(113)), (&[21], None), (&[], None)] {
                    let mut charstring: Vec<u8> = (0..len).map(|i| 32 + 11 * i as u8).collect();
                    let mut expected: Vec<i32> = (0..len).map(|i| 11 * i as i32 - 107).collect();
                    charstring.splice(place..place, other.iter().copied());
                    let mut taken = charstring.len();
                    if let Some(value) = value {
                        expected.insert(place, value);
                    } else if !other.is_empty() {
                        expected.truncate(place);
                        taken = place;
                    }
                    let mut stack = Stack::new();
                    // Leave fixed point values behind, which must not matter
                    for _ in 0..30 {
                        stack.push(Fixed::ONE).unwrap();
                    }
                    stack.clear();
                    assert_eq!(stack.push_ints(&charstring), taken);
                    let ints: Vec<_> = (0..stack.len())
                        .map(|i| stack.get_i32(i).unwrap())
                        .collect();
                    assert_eq!(ints, expected);
                }
            }
        }
        // The first and last bytes of that kind, and those next to them. Two
        // of the last make one integer.
        for (byte, expected) in [
            (31, &[][..]),
            (32, &[-107; 8]),
            (246, &[107; 8]),
            (247, &[355; 4]),
        ] {
            let mut stack = Stack::new();
            stack.push_ints(&[byte; 8]);
            let ints: Vec<_> = (0..stack.len())
                .map(|i| stack.get_i32(i).unwrap())
                .collect();
            assert_eq!(ints, expected);
        }
    }

    #[test]
    fn push_ints_stops_at_full_stack() {
        let mut stack = Stack::new();
        stack.push(Fixed::ONE).unwrap();
        let charstring = [140u8; MAX_STACK + 10];
        assert_eq!(stack.push_ints(&charstring), MAX_STACK - 1);
        assert_eq!(stack.len(), MAX_STACK);
        assert_eq!(stack.get_fixed(0).unwrap(), Fixed::ONE);
        assert_eq!(stack.get_i32(MAX_STACK - 1).unwrap(), 1);
        assert_eq!(stack.push_ints(&charstring), 0);
        // A two byte integer does not fit either
        stack.drop(1);
        assert_eq!(stack.push_ints(&[247, 0, 247, 0]), 2);
        assert_eq!(stack.len(), MAX_STACK);
    }

    #[test]
    fn invalid_access_yields_zero() {
        let mut stack = Stack::new();
        assert_eq!(stack.pop_i32().unwrap(), 0);
        assert_eq!(stack.pop_fixed().unwrap(), Fixed::ZERO);
        assert_eq!(stack.get_i32(10).unwrap(), 0);
        assert_eq!(stack.get_fixed(10).unwrap(), Fixed::ZERO);
        // In this case, we get the first valid value followed by the
        // remainder of the requested array size padded with zeros
        stack.push(5).unwrap();
        assert_eq!(
            stack.fixed_array::<3>(0).unwrap(),
            [Fixed::from_i32(5), Fixed::ZERO, Fixed::ZERO]
        );
    }

    #[test]
    fn exch() {
        let mut stack = Stack::new();
        stack.push(4).unwrap();
        stack.push(Fixed::from_f64(2.5)).unwrap();
        stack.exch().unwrap();
        assert_eq!(stack.pop_i32().unwrap(), 4);
        assert_eq!(stack.pop_fixed().unwrap(), Fixed::from_f64(2.5));
        // Error when we don't have at least two elements
        stack.clear();
        stack.push(1).unwrap();
        assert!(stack.exch().is_err());
    }

    #[test]
    fn div() {
        let mut stack = Stack::new();
        // Simple division
        stack.push(200).unwrap();
        stack.push(50).unwrap();
        stack.div(false).unwrap();
        assert_eq!(stack.pop_fixed().unwrap(), Fixed::from_i32(4));
        stack.push(Fixed::from_f64(151.0)).unwrap();
        stack.push(2).unwrap();
        stack.div(false).unwrap();
        assert_eq!(stack.pop_fixed().unwrap(), Fixed::from_f64(75.5));
        // Handle large numbers (magnitude greater than 32k)
        stack.push(40000).unwrap();
        stack.push(20).unwrap();
        stack.div(true).unwrap();
        assert_eq!(stack.pop_fixed().unwrap(), Fixed::from_i32(2000));
        stack.push(-40000).unwrap();
        stack.push(20).unwrap();
        stack.div(true).unwrap();
        assert_eq!(stack.pop_fixed().unwrap(), Fixed::from_i32(-2000));
    }

    #[test]
    fn set() {
        let mut stack = Stack::new();
        stack.push(0).unwrap();
        stack.push(0).unwrap();
        stack.push(0).unwrap();
        stack.set(0, Fixed::from_f64(-4.2)).unwrap();
        stack.set(2, 25).unwrap();
        assert_eq!(
            stack.fixed_array(0).unwrap(),
            [Fixed::from_f64(-4.2), Fixed::ZERO, Fixed::from_f64(25.0)]
        );
    }

    #[test]
    fn drop() {
        let mut stack = Stack::new();
        for _ in 0..20 {
            stack.push(0).unwrap();
        }
        assert_eq!(stack.len(), 20);
        stack.drop(4);
        assert_eq!(stack.len(), 16);
        stack.drop(10);
        assert_eq!(stack.len(), 6);
        // Only 6 left, but be lenient because processing fonts is often
        // best effort
        stack.drop(7);
        assert_eq!(stack.len(), 0);
    }
}
