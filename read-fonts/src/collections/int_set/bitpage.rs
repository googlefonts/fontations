//! Stores a page of bits, used inside of bitset's.

use alloc::vec::Vec;
use std::{hash::Hash, ops::RangeInclusive};

// the integer type underlying our bit set
type Element = u64;

// the number of elements in a page
const PAGE_SIZE: u32 = 8;
// the length of an element in bytes
const ELEM_SIZE: u32 = std::mem::size_of::<Element>() as u32;
// the length of an element in bits
const ELEM_BITS: u32 = ELEM_SIZE * 8;
// mask out bits of a value not used to index into an element
const ELEM_MASK: u32 = ELEM_BITS - 1;
// the number of bits in a page
pub(crate) const PAGE_BITS: u32 = ELEM_BITS * PAGE_SIZE;
// mask out the bits of a value not used to index into a page
const PAGE_MASK: u32 = PAGE_BITS - 1;

/// A fixed size (512 bits wide) page of bits that records integer set membership from `[0, 511]`.
#[derive(Clone)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct BitPage {
    storage: [Element; PAGE_SIZE as usize],
    length: u32,
}

impl BitPage {
    /// Create a new page with no bits set.
    pub(crate) fn new_zeroes() -> Self {
        Self {
            storage: [0; PAGE_SIZE as usize],
            length: 0,
        }
    }

    pub(crate) fn recompute_length(&mut self) {
        self.length = self.storage.iter().copied().map(u64::count_ones).sum();
    }

    /// Returns the number of members in this page.
    pub(crate) fn len(&self) -> u32 {
        self.length
    }

    /// Returns true if this page has no members.
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns true if this page has any members in common with `other`.
    #[inline]
    pub(crate) fn intersects_set(&self, other: &BitPage) -> bool {
        // Accumulate across the whole 64-byte page without early exit so LLVM
        // can unroll and auto-vectorize this into branchless SIMD (unlike
        // `.any()`, which lowers to a 7-branch scalar chain).
        //
        // Verified to lower to `<8 x i64>` vector ops with no branches on
        // x86-64 (SSE2, SSE4.2, AVX2, AVX-512) and ARM (AArch64/ARMv7 NEON,
        // and fully unrolled scalar on thumbv7em).
        let mut acc = 0;
        for (a, b) in self.storage.iter().zip(other.storage.iter()) {
            acc |= *a & *b;
        }
        acc != 0
    }

    /// Returns true if this page is a subset of `other`.
    #[inline]
    pub(crate) fn is_subset(&self, other: &BitPage) -> bool {
        // Accumulate across the whole 64-byte page without early exit so LLVM
        // can unroll and auto-vectorize this into branchless SIMD (unlike
        // `.all()`, which lowers to a branchy scalar chain) and avoid touching
        // `self.length` on a second cache line.
        let mut diff = 0;
        for (a, b) in self.storage.iter().zip(other.storage.iter()) {
            diff |= *a & !*b;
        }
        diff == 0
    }

    /// Returns the number of members present in both `self` and `other`.
    pub(crate) fn intersection_len(&self, other: &BitPage) -> u32 {
        self.storage
            .iter()
            .zip(other.storage.iter())
            .map(|(a, b)| (*a & *b).count_ones())
            .sum()
    }

    // TODO(garretrieger): iterator that starts after some value (similar to next in hb).
    // TODO(garretrieger): reverse iterator.

    /// Iterator over the members of this page.
    pub(crate) fn iter(&self) -> impl DoubleEndedIterator<Item = u32> + '_ {
        self.storage
            .iter()
            .enumerate()
            .filter(|(_, elem)| **elem != 0)
            .flat_map(|(i, elem)| {
                let base = i as u32 * ELEM_BITS;
                Iter::new(*elem).map(move |idx| base + idx)
            })
    }

    /// Iterator over the members of this page starting from value.
    ///
    /// So value is included in the iterator if it's in the page.
    pub(crate) fn iter_from(&self, value: u32) -> impl DoubleEndedIterator<Item = u32> + '_ {
        let start_index = Self::element_index(value);
        self.storage[start_index..]
            .iter()
            .enumerate()
            .filter(|(_, elem)| **elem != 0)
            .flat_map(move |(i, elem)| {
                let i = i + start_index;
                let base = i as u32 * ELEM_BITS;
                let it = if start_index == i {
                    let index_in_elem = value & ELEM_MASK;
                    Iter::from(*elem, index_in_elem)
                } else {
                    Iter::new(*elem)
                };
                it.map(move |idx| base + idx)
            })
    }

    /// Iterator over the ranges in this page.
    pub(crate) fn iter_ranges(&self) -> RangeIter<'_> {
        RangeIter {
            page: self,
            next_value_to_check: 0,
        }
    }

    /// Returns the smallest member of this page that is `>= (value % page width)`, if any.
    pub(crate) fn first_from(&self, value: u32) -> Option<u32> {
        self.first_set_bit_from(value, |elem| elem)
    }

    /// Returns the smallest value `>= (value % page width)` that is not a member of this page,
    /// if any.
    pub(crate) fn first_absent_from(&self, value: u32) -> Option<u32> {
        self.first_set_bit_from(value, |elem| !elem)
    }

    /// Returns the index of the first set bit at or after `(value % page width)` in the
    /// elements of this page transformed by `bits`.
    fn first_set_bit_from(&self, value: u32, bits: impl Fn(Element) -> Element) -> Option<u32> {
        let start_index = Self::element_index(value);
        // Clears the bits below `value` in its element.
        let mut mask = Element::MAX << (value & ELEM_MASK);
        for (i, elem) in self.storage[start_index..].iter().enumerate() {
            let masked = bits(*elem) & mask;
            if masked != 0 {
                return Some((start_index + i) as u32 * ELEM_BITS + masked.trailing_zeros());
            }
            mask = Element::MAX;
        }
        None
    }

    /// Last bit at or below the cursor with the requested membership.
    pub(super) fn last_matching_from(&self, value: u32, member: bool) -> Option<u32> {
        let index = Self::element_index(value);
        let mut mask = Element::MAX >> (ELEM_MASK - (value & ELEM_MASK));
        for (i, &word) in self.storage[..=index].iter().enumerate().rev() {
            let bits = (if member { word } else { !word }) & mask;
            if bits != 0 {
                return Some(i as u32 * ELEM_BITS + (ELEM_MASK - bits.leading_zeros()));
            }
            mask = Element::MAX;
        }
        None
    }

    /// Marks `(val % page width)` a member of this set and returns `true` if it is newly added.
    #[inline(always)]
    pub(crate) fn insert(&mut self, val: u32) -> bool {
        let el_mut = self.element_mut(val);
        let mask = elem_index_bit_mask(val);
        let is_new = (*el_mut & mask) == 0;
        *el_mut |= mask;
        self.length += is_new as u32;
        is_new
    }

    /// Marks all values `[first, last]` as members of this set.
    pub(crate) fn insert_range(&mut self, first: u32, last: u32) {
        let first = first & PAGE_MASK;
        let last = last & PAGE_MASK;
        let first_elem_idx = first / ELEM_BITS;
        let last_elem_idx = last / ELEM_BITS;

        let mut added = 0;
        for elem_idx in first_elem_idx..=last_elem_idx {
            let elem_start = first.max(elem_idx * ELEM_BITS) & ELEM_MASK;
            let elem_last = last.min(((elem_idx + 1) * ELEM_BITS) - 1) & ELEM_MASK;

            let end_shift = ELEM_BITS - elem_last - 1;
            let mask = u64::MAX << (elem_start + end_shift);
            let mask = mask >> end_shift;

            let elem = &mut self.storage[elem_idx as usize];
            added += (mask & !*elem).count_ones();
            *elem |= mask;
        }

        self.length += added;
    }

    /// Marks all values `[first, last]` as not members of this set.
    pub(crate) fn remove_range(&mut self, first: u32, last: u32) {
        let first = first & PAGE_MASK;
        let last = last & PAGE_MASK;
        let first_elem_idx = first / ELEM_BITS;
        let last_elem_idx = last / ELEM_BITS;

        let mut removed = 0;
        for elem_idx in first_elem_idx..=last_elem_idx {
            let elem_start = first.max(elem_idx * ELEM_BITS) & ELEM_MASK;
            let elem_last = last.min(((elem_idx + 1) * ELEM_BITS) - 1) & ELEM_MASK;

            let end_shift = ELEM_BITS - elem_last - 1;
            let mask = (u64::MAX << (elem_start + end_shift)) >> end_shift;

            let elem = &mut self.storage[elem_idx as usize];
            let cleared = *elem & mask;
            if cleared != 0 {
                removed += cleared.count_ones();
                *elem &= !mask;
            }
        }

        self.length -= removed;
    }

    pub(crate) fn clear(&mut self) {
        for elem in self.storage.iter_mut() {
            *elem = 0;
        }
        self.length = 0;
    }

    /// Removes `(val % page width)` from this set.
    pub(crate) fn remove(&mut self, val: u32) -> bool {
        let ret = self.contains(val);
        *self.element_mut(val) &= !elem_index_bit_mask(val);
        self.length -= ret as u32;
        ret
    }

    /// Return true if `(val % page width)` is a member of this set.
    pub(crate) fn contains(&self, val: u32) -> bool {
        (*self.element(val) & elem_index_bit_mask(val)) != 0
    }

    #[cfg(test)]
    pub(crate) fn union(a: &BitPage, b: &BitPage) -> BitPage {
        a.process(b, |a, b| a | b)
    }

    /// Unions `other` into `self` and returns the number of newly added members.
    #[inline]
    pub(crate) fn union_in_place(&mut self, other: &BitPage) -> u32 {
        // Compute newly-added bits in a single unrolled pass so LLVM keeps them in
        // SIMD registers, skips stores+popcount when `other` adds nothing, and
        // auto-vectorizes the popcount when bits change.
        let mut new_bits = [0; PAGE_SIZE as usize];
        let mut any = 0;
        for ((nb, &dst), &src) in new_bits.iter_mut().zip(&self.storage).zip(&other.storage) {
            *nb = src & !dst;
            any |= *nb;
        }
        if any == 0 {
            return 0;
        }
        if self.is_empty() {
            *self = other.clone();
            return self.length;
        }
        for (dst, &nb) in self.storage.iter_mut().zip(new_bits.iter()) {
            *dst |= nb;
        }
        let added: u32 = new_bits.iter().copied().map(u64::count_ones).sum();
        self.length += added;
        added
    }

    /// Retains only members present in both `self` and `other`, returning the number of removed members.
    #[inline]
    pub(crate) fn intersect_in_place(&mut self, other: &BitPage) -> u32 {
        let mut cleared = [0; PAGE_SIZE as usize];
        let mut any = 0;
        for ((c, &dst), &src) in cleared.iter_mut().zip(&self.storage).zip(&other.storage) {
            *c = dst & !src;
            any |= *c;
        }
        if any == 0 {
            return 0;
        }
        for (dst, &c) in self.storage.iter_mut().zip(cleared.iter()) {
            *dst ^= c;
        }
        let removed: u32 = cleared.iter().copied().map(u64::count_ones).sum();
        self.length -= removed;
        removed
    }

    /// Removes all members of `other` from `self`, returning the number of removed members.
    #[inline]
    pub(crate) fn subtract_in_place(&mut self, other: &BitPage) -> u32 {
        let mut cleared = [0; PAGE_SIZE as usize];
        let mut any = 0;
        for ((c, &dst), &src) in cleared.iter_mut().zip(&self.storage).zip(&other.storage) {
            *c = dst & src;
            any |= *c;
        }
        if any == 0 {
            return 0;
        }
        for (dst, &c) in self.storage.iter_mut().zip(cleared.iter()) {
            *dst ^= c;
        }
        let removed: u32 = cleared.iter().copied().map(u64::count_ones).sum();
        self.length -= removed;
        removed
    }

    /// Returns a page holding only the members of `self` in `[first, last]` (modulo page width).
    #[cfg(test)]
    pub(crate) fn masked_range(&self, first: u32, last: u32) -> BitPage {
        let first = first & PAGE_MASK;
        let last = last & PAGE_MASK;
        debug_assert!(first <= last);
        let first_elem_idx = first / ELEM_BITS;
        let last_elem_idx = last / ELEM_BITS;

        let mut out = BitPage::new_zeroes();
        for elem_idx in first_elem_idx..=last_elem_idx {
            let elem_start = first.max(elem_idx * ELEM_BITS) & ELEM_MASK;
            let elem_last = last.min(((elem_idx + 1) * ELEM_BITS) - 1) & ELEM_MASK;

            let end_shift = ELEM_BITS - elem_last - 1;
            let mask = (u64::MAX << (elem_start + end_shift)) >> end_shift;
            out.storage[elem_idx as usize] = self.storage[elem_idx as usize] & mask;
        }
        out.recompute_length();
        out
    }

    /// Returns true if this page has any bit set in `[first, last]` (modulo page width).
    #[cfg(any(feature = "std", test))]
    #[inline]
    pub(crate) fn has_bits_in_range(&self, first: u32, last: u32) -> bool {
        let first = first & PAGE_MASK;
        let last = last & PAGE_MASK;
        debug_assert!(first <= last);
        let first_elem = (first / ELEM_BITS) as usize;
        let last_elem = (last / ELEM_BITS) as usize;
        let start_mask = Element::MAX << (first & ELEM_MASK);
        let end_mask = Element::MAX >> (ELEM_MASK - (last & ELEM_MASK));

        if first_elem == last_elem {
            return (self.storage[first_elem] & start_mask & end_mask) != 0;
        }
        let mut acc =
            (self.storage[first_elem] & start_mask) | (self.storage[last_elem] & end_mask);
        for &word in &self.storage[first_elem + 1..last_elem] {
            acc |= word;
        }
        acc != 0
    }

    /// Unions members of `other` in `[first, last]` (modulo page width) into `self`,
    /// returning the number of newly added members.
    #[cfg(any(feature = "std", test))]
    #[inline]
    pub(crate) fn union_range_from(&mut self, other: &BitPage, first: u32, last: u32) -> u32 {
        let first = first & PAGE_MASK;
        let last = last & PAGE_MASK;
        debug_assert!(first <= last);
        let first_elem = (first / ELEM_BITS) as usize;
        let last_elem = (last / ELEM_BITS) as usize;
        let start_mask = Element::MAX << (first & ELEM_MASK);
        let end_mask = Element::MAX >> (ELEM_MASK - (last & ELEM_MASK));

        if first_elem == last_elem {
            let bits = other.storage[first_elem] & start_mask & end_mask;
            let dst = &mut self.storage[first_elem];
            let new_bits = bits & !*dst;
            if new_bits == 0 {
                return 0;
            }
            *dst |= bits;
            let added = new_bits.count_ones();
            self.length += added;
            return added;
        }

        let mut added = 0;
        let first_bits = other.storage[first_elem] & start_mask;
        let dst_first = &mut self.storage[first_elem];
        let new_first = first_bits & !*dst_first;
        if new_first != 0 {
            *dst_first |= first_bits;
            added += new_first.count_ones();
        }
        for (dst, &src) in self.storage[first_elem + 1..last_elem]
            .iter_mut()
            .zip(&other.storage[first_elem + 1..last_elem])
        {
            let new_bits = src & !*dst;
            if new_bits != 0 {
                *dst |= src;
                added += new_bits.count_ones();
            }
        }
        let last_bits = other.storage[last_elem] & end_mask;
        let dst_last = &mut self.storage[last_elem];
        let new_last = last_bits & !*dst_last;
        if new_last != 0 {
            *dst_last |= last_bits;
            added += new_last.count_ones();
        }
        self.length += added;
        added
    }

    #[cfg(test)]
    pub(crate) fn intersect(a: &BitPage, b: &BitPage) -> BitPage {
        a.process(b, |a, b| a & b)
    }

    pub(crate) fn symmetric_difference(a: &BitPage, b: &BitPage) -> BitPage {
        a.process(b, |a, b| a ^ b)
    }

    pub(crate) fn subtract(a: &BitPage, b: &BitPage) -> BitPage {
        a.process(b, |a, b| a & !b)
    }

    fn process<Op>(&self, other: &BitPage, op: Op) -> BitPage
    where
        Op: Fn(Element, Element) -> Element,
    {
        let mut out = BitPage::new_zeroes();
        for i in 0usize..(PAGE_SIZE as usize) {
            out.storage[i] = op(self.storage[i], other.storage[i]);
        }
        out.recompute_length();
        out
    }

    fn element(&self, value: u32) -> &Element {
        &self.storage[Self::element_index(value)]
    }

    fn element_mut(&mut self, value: u32) -> &mut Element {
        &mut self.storage[Self::element_index(value)]
    }

    const fn element_index(value: u32) -> usize {
        (value as usize & PAGE_MASK as usize) / (ELEM_BITS as usize)
    }
}

/// returns the bit to set in an element for this value
const fn elem_index_bit_mask(value: u32) -> Element {
    1 << (value & ELEM_MASK)
}

struct Iter {
    val: Element,
    forward_index: i32,
    backward_index: i32,
}

impl Iter {
    fn new(elem: Element) -> Iter {
        Iter {
            val: elem,
            forward_index: 0,
            backward_index: ELEM_BITS as i32 - 1,
        }
    }

    /// Construct an iterator that starts at `index`
    ///
    /// Specifically if `index` bit is set it will be returned on the first call to `next()`.
    fn from(elem: Element, index: u32) -> Iter {
        Iter {
            val: elem,
            forward_index: index as i32, // index is at most 63
            backward_index: ELEM_BITS as i32 - 1,
        }
    }
}

impl Iterator for Iter {
    type Item = u32;

    fn next(&mut self) -> Option<Self::Item> {
        if self.forward_index > self.backward_index {
            return None;
        }
        let mask = (1u64 << self.forward_index) - 1;
        let masked = self.val & !mask;
        let next_index = masked.trailing_zeros() as i32;
        if next_index > self.backward_index {
            return None;
        }
        self.forward_index = next_index + 1;
        Some(next_index as u32)
    }
}

impl DoubleEndedIterator for Iter {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.backward_index < self.forward_index {
            return None;
        }

        let mask = 1u64
            .checked_shl(self.backward_index as u32 + 1)
            .map(|v| v - 1)
            .unwrap_or(Element::MAX);
        let masked = self.val & mask;
        let next_index = (ELEM_BITS as i32) - (masked.leading_zeros() as i32) - 1;
        if next_index < self.forward_index {
            return None;
        }
        self.backward_index = next_index - 1;
        Some(next_index as u32)
    }
}

pub(crate) struct RangeIter<'a> {
    page: &'a BitPage,
    next_value_to_check: u32,
}

impl RangeIter<'_> {
    fn next_range_in_element(&self) -> Option<RangeInclusive<u32>> {
        if self.next_value_to_check >= PAGE_BITS {
            return None;
        }

        let element = self.page.element(self.next_value_to_check);
        let element_bit = (self.next_value_to_check & ELEM_MASK) as u64;
        let major = self.next_value_to_check & !ELEM_MASK;

        let mask = !((1 << element_bit) - 1);
        let range_start = (element & mask).trailing_zeros();
        if range_start == ELEM_BITS {
            // There's no remaining values in this element.
            return None;
        }

        let mask = (1 << range_start) - 1;
        let range_end = (element | mask).trailing_ones() - 1;

        Some((major + range_start)..=(major + range_end))
    }
}

impl Iterator for RangeIter<'_> {
    type Item = RangeInclusive<u32>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut current_range = self.next_range_in_element();
        loop {
            let element_end = (self.next_value_to_check & !ELEM_MASK) + ELEM_BITS - 1;
            let Some(range) = current_range.clone() else {
                // No more ranges in the current element, move to the next one.
                self.next_value_to_check = element_end + 1;
                if self.next_value_to_check < PAGE_BITS {
                    current_range = self.next_range_in_element();
                    continue;
                } else {
                    return None;
                }
            };

            self.next_value_to_check = range.end() + 1;
            if *range.end() == element_end {
                let continuation = self.next_range_in_element();
                if let Some(continuation) = continuation {
                    if *continuation.start() == element_end + 1 {
                        current_range = Some(*range.start()..=*continuation.end());
                        continue;
                    }
                }
            }

            break;
        }

        current_range
    }
}

impl Default for BitPage {
    fn default() -> Self {
        Self::new_zeroes()
    }
}

impl std::fmt::Debug for BitPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        let values: Vec<_> = self.iter().collect();
        std::fmt::Debug::fmt(&values, f)
    }
}

impl Hash for BitPage {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.storage.hash(state);
    }
}

impl std::cmp::PartialEq for BitPage {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        // Accumulate XOR across the whole 64-byte page so LLVM lowers this to
        // inline branchless SIMD instead of calling libc `bcmp`/`memcmp`.
        let mut diff = 0;
        for (a, b) in self.storage.iter().zip(other.storage.iter()) {
            diff |= *a ^ *b;
        }
        diff == 0
    }
}

impl std::cmp::Eq for BitPage {}

#[cfg(test)]
mod test {
    use std::collections::HashSet;

    use super::*;

    impl BitPage {
        /// Create a new page with all bits set.
        fn new_ones() -> Self {
            Self {
                storage: [Element::MAX; PAGE_SIZE as usize],
                length: PAGE_SIZE * ELEM_BITS,
            }
        }
    }

    impl FromIterator<u32> for BitPage {
        fn from_iter<I: IntoIterator<Item = u32>>(iter: I) -> Self {
            let mut out = BitPage::new_zeroes();
            for v in iter {
                out.insert(v);
            }
            out
        }
    }

    #[test]
    fn test_iter_bit_indices() {
        let items: Vec<_> = Iter::new(0).collect();
        assert_eq!(items.len(), 0);

        let items: Vec<_> = Iter::new(1).collect();
        assert_eq!(items, vec![0]);

        let items: Vec<_> = Iter::new(0b1100).collect();
        assert_eq!(items, vec![2, 3]);

        let items: Vec<_> = Iter::new(1 << 63).collect();
        assert_eq!(items, vec![63]);

        let items: Vec<_> = Iter::new((1 << 47) | (1 << 63)).collect();
        assert_eq!(items, vec![47, 63]);

        assert_eq!(Iter::new(Element::MAX).max(), Some(ELEM_BITS - 1));
        assert_eq!(Iter::new(Element::MAX).min(), Some(0));
    }

    #[test]
    fn first_from() {
        let page = BitPage::new_zeroes();
        assert_eq!(page.first_from(0), None);
        assert_eq!(page.first_from(511), None);

        let page: BitPage = [3, 63, 64, 200, 511].into_iter().collect();
        assert_eq!(page.first_from(0), Some(3));
        assert_eq!(page.first_from(3), Some(3));
        assert_eq!(page.first_from(4), Some(63));
        assert_eq!(page.first_from(63), Some(63));
        assert_eq!(page.first_from(64), Some(64));
        assert_eq!(page.first_from(65), Some(200));
        assert_eq!(page.first_from(201), Some(511));
        assert_eq!(page.first_from(511), Some(511));
        // values are taken modulo the page width
        assert_eq!(page.first_from(512 + 4), Some(63));

        let page = BitPage::new_ones();
        for value in 0..PAGE_BITS {
            assert_eq!(page.first_from(value), Some(value));
        }
    }

    #[test]
    fn first_absent_from() {
        let page = BitPage::new_ones();
        assert_eq!(page.first_absent_from(0), None);
        assert_eq!(page.first_absent_from(511), None);

        let mut page = BitPage::new_ones();
        for v in [3, 63, 64, 200, 511] {
            page.remove(v);
        }
        assert_eq!(page.first_absent_from(0), Some(3));
        assert_eq!(page.first_absent_from(3), Some(3));
        assert_eq!(page.first_absent_from(4), Some(63));
        assert_eq!(page.first_absent_from(63), Some(63));
        assert_eq!(page.first_absent_from(64), Some(64));
        assert_eq!(page.first_absent_from(65), Some(200));
        assert_eq!(page.first_absent_from(201), Some(511));
        assert_eq!(page.first_absent_from(511), Some(511));
        // values are taken modulo the page width
        assert_eq!(page.first_absent_from(512 + 4), Some(63));

        let page = BitPage::new_zeroes();
        for value in 0..PAGE_BITS {
            assert_eq!(page.first_absent_from(value), Some(value));
        }
    }

    #[test]
    fn last_matching_from() {
        let sparse = [1, 63, 64, 130, 510].into_iter().collect();
        for page in [BitPage::new_zeroes(), sparse, BitPage::new_ones()] {
            for cursor in 0..PAGE_BITS {
                for member in [false, true] {
                    let expected = (0..=cursor).rev().find(|&i| page.contains(i) == member);
                    assert_eq!(page.last_matching_from(cursor, member), expected);
                    // A global cursor addresses the same bit within the page.
                    assert_eq!(
                        page.last_matching_from(PAGE_BITS + cursor, member),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn test_iter_bit_indices_backwards() {
        let mut it = Iter::new(0);
        assert_eq!(None, it.next());
        assert_eq!(None, it.next_back());

        let mut it = Iter::new((1 << 1) | (1 << 2) | (1 << 3) | (1 << 4) | (1 << 5) | (1 << 6));
        assert_eq!(Some(1), it.next());
        assert_eq!(Some(6), it.next_back());
        assert_eq!(Some(5), it.next_back());
        assert_eq!(Some(2), it.next());
        assert_eq!(Some(3), it.next());
        assert_eq!(Some(4), it.next());
        assert_eq!(None, it.next());
        assert_eq!(None, it.next_back());

        let mut it = Iter::new(1);
        assert_eq!(Some(0), it.next_back());
        assert_eq!(None, it.next_back());

        let mut it = Iter::new(1 << 63);
        assert_eq!(Some(63), it.next_back());
        assert_eq!(None, it.next_back());

        let mut it = Iter::new((1 << 63) | (1 << 62));
        assert_eq!(Some(63), it.next_back());
        assert_eq!(Some(62), it.next_back());
        assert_eq!(None, it.next_back());

        let mut it = Iter::new((1 << 63) | (1 << 32));
        assert_eq!(Some(63), it.next_back());
        assert_eq!(Some(32), it.next_back());
        assert_eq!(None, it.next_back());
    }

    #[test]
    fn page_init() {
        let page = BitPage::new_zeroes();
        assert_eq!(page.len(), 0);
        assert!(page.is_empty());
    }

    #[test]
    fn page_init_ones() {
        let page = BitPage::new_ones();
        assert_eq!(page.len(), 512);
        assert!(!page.is_empty());
    }

    #[test]
    fn page_contains_empty() {
        let page = BitPage::new_zeroes();
        assert!(!page.contains(0));
        assert!(!page.contains(1));
        assert!(!page.contains(75475));
    }

    #[test]
    fn page_contains_all() {
        let page = BitPage::new_ones();
        assert!(page.contains(0));
        assert!(page.contains(1));
        assert!(page.contains(75475));
    }

    #[test]
    fn page_insert() {
        for val in 0..=1025 {
            let mut page = BitPage::new_zeroes();
            assert!(!page.contains(val), "unexpected {val} (1)");
            page.insert(val);
            assert!(page.contains(val), "missing {val}");
            assert!(!page.contains(val.wrapping_sub(1)), "unexpected {val} (2)");
        }
    }

    #[test]
    fn page_insert_range() {
        fn page_for_range(first: u32, last: u32) -> BitPage {
            let mut page = BitPage::new_zeroes();
            for i in first..=last {
                page.insert(i);
            }
            page
        }

        for range in [
            (0, 0),
            (0, 1),
            (1, 15),
            (5, 63),
            (64, 67),
            (69, 72),
            (69, 127),
            (32, 345),
            (512 + 32, 512 + 345),
            (0, 511),
        ] {
            let mut page = BitPage::new_zeroes();
            page.insert_range(range.0, range.1);
            assert_eq!(page, page_for_range(range.0, range.1), "{range:?}");
        }
    }

    #[test]
    fn page_insert_return() {
        let mut page = BitPage::new_zeroes();
        assert!(page.insert(123));
        assert!(!page.insert(123));
    }

    #[test]
    fn page_remove() {
        for val in 0..=1025 {
            let mut page = BitPage::new_ones();
            assert!(page.contains(val), "missing {val} (1)");
            assert!(page.remove(val));
            assert!(!page.remove(val));
            assert!(!page.contains(val), "unexpected {val}");
            assert!(page.contains(val.wrapping_sub(1)), "missing {val} (2)");
        }
    }

    #[test]
    fn page_remove_range() {
        fn page_for_range(first: u32, last: u32) -> BitPage {
            let mut page = BitPage::new_ones();
            for i in first..=last {
                page.remove(i);
            }
            page
        }

        for exclude_range in [
            (0, 0),
            (0, 1),
            (1, 15),
            (5, 63),
            (64, 67),
            (69, 72),
            (69, 127),
            (32, 345),
            (0, 511),
            (512 + 32, 512 + 345),
        ] {
            let mut page = BitPage::new_ones();
            page.remove_range(exclude_range.0, exclude_range.1);
            assert_eq!(
                page,
                page_for_range(exclude_range.0, exclude_range.1),
                "{exclude_range:?}"
            );
        }
    }

    #[test]
    fn clear() {
        let mut zeroes = BitPage::new_zeroes();
        let mut ones = BitPage::new_ones();

        zeroes.clear();
        assert_eq!(zeroes.len(), 0);
        assert_eq!(zeroes.iter().next(), None);

        zeroes.insert_range(10, 300);
        zeroes.clear();
        assert_eq!(zeroes.len(), 0);
        assert_eq!(zeroes.iter().next(), None);

        ones.clear();
        assert_eq!(ones.len(), 0);
        assert_eq!(ones.iter().next(), None);
    }

    #[test]
    fn remove_to_empty_page() {
        let mut page = BitPage::new_zeroes();

        page.insert(13);
        assert!(!page.is_empty());

        page.remove(13);
        assert!(page.is_empty());
    }

    #[test]
    fn page_iter() {
        let mut page = BitPage::new_zeroes();

        page.insert(0);
        page.insert(12);
        page.insert(13);
        page.insert(63);
        page.insert(64);
        page.insert(511);
        page.insert(23);
        page.insert(400);
        page.insert(78);

        let items: Vec<_> = page.iter().collect();
        assert_eq!(items, vec![0, 12, 13, 23, 63, 64, 78, 400, 511,])
    }

    #[test]
    fn page_iter_overflow() {
        let mut page = BitPage::new_zeroes();
        page.insert(0);
        let mut it = page.iter();
        assert_eq!(Some(0), it.next_back());
        assert_eq!(None, it.next());
    }

    #[test]
    fn page_iter_from() {
        let mut page = BitPage::new_zeroes();
        let items: Vec<_> = page.iter_from(0).collect();
        assert!(items.is_empty());
        let items: Vec<_> = page.iter_from(256).collect();
        assert!(items.is_empty());

        page.insert(1);
        page.insert(12);
        page.insert(13);
        page.insert(63);
        page.insert(64);
        page.insert(511);
        page.insert(23);
        page.insert(400);
        page.insert(78);

        let items: Vec<_> = page.iter_from(0).collect();
        assert_eq!(items, vec![1, 12, 13, 23, 63, 64, 78, 400, 511,]);

        page.insert(0);
        let items: Vec<_> = page.iter_from(0).collect();
        assert_eq!(items, vec![0, 1, 12, 13, 23, 63, 64, 78, 400, 511,]);

        let items: Vec<_> = page.iter_from(1).collect();
        assert_eq!(items, vec![1, 12, 13, 23, 63, 64, 78, 400, 511,]);

        let items: Vec<_> = page.iter_from(2).collect();
        assert_eq!(items, vec![12, 13, 23, 63, 64, 78, 400, 511,]);

        let items: Vec<_> = page.iter_from(63).collect();
        assert_eq!(items, vec![63, 64, 78, 400, 511,]);

        let items: Vec<_> = page.iter_from(256).collect();
        assert_eq!(items, vec![400, 511]);

        let items: Vec<_> = page.iter_from(511).collect();
        assert_eq!(items, vec![511]);

        let items: Vec<_> = page.iter_from(512).collect(); // page has 511 values, so 512 wraps around and acts like '0'
        assert_eq!(items, vec![0, 1, 12, 13, 23, 63, 64, 78, 400, 511,]);

        let items: Vec<_> = page.iter_from(515).collect(); // page has 511 values, so 515 wraps around and acts like '3'
        assert_eq!(items, vec![12, 13, 23, 63, 64, 78, 400, 511,]);

        let items: Vec<_> = page.iter_from(390).collect();
        assert_eq!(items, vec![400, 511]);

        let items: Vec<_> = page.iter_from(400).collect();
        assert_eq!(items, vec![400, 511]);

        let items: Vec<_> = page.iter_from(401).collect();
        assert_eq!(items, vec![511]);
    }

    #[test]
    fn page_iter_after_rev() {
        let mut page = BitPage::new_zeroes();
        let items: Vec<_> = page.iter_from(0).collect();
        assert!(items.is_empty());
        let items: Vec<_> = page.iter_from(256).collect();
        assert!(items.is_empty());

        page.insert(1);
        page.insert(12);
        page.insert(13);
        page.insert(63);
        page.insert(64);
        page.insert(511);
        page.insert(23);
        page.insert(400);
        page.insert(78);

        let items: Vec<_> = page.iter_from(0).rev().collect();
        assert_eq!(items, vec![511, 400, 78, 64, 63, 23, 13, 12, 1]);

        page.insert(0);
        let items: Vec<_> = page.iter_from(0).rev().collect();
        assert_eq!(items, vec![511, 400, 78, 64, 63, 23, 13, 12, 1, 0]);

        let items: Vec<_> = page.iter_from(1).rev().collect();
        assert_eq!(items, vec![511, 400, 78, 64, 63, 23, 13, 12, 1]);

        let items: Vec<_> = page.iter_from(63).rev().collect();
        assert_eq!(items, vec![511, 400, 78, 64, 63]);

        let items: Vec<_> = page.iter_from(256).rev().collect();
        assert_eq!(items, vec![511, 400]);

        let items: Vec<_> = page.iter_from(512).rev().collect();
        assert_eq!(items, vec![511, 400, 78, 64, 63, 23, 13, 12, 1, 0]);

        let items: Vec<_> = page.iter_from(390).rev().collect();
        assert_eq!(items, vec![511, 400]);

        let items: Vec<_> = page.iter_from(400).rev().collect();
        assert_eq!(items, vec![511, 400]);

        let items: Vec<_> = page.iter_from(401).rev().collect();
        assert_eq!(items, vec![511]);
    }

    fn check_iter_ranges(ranges: Vec<RangeInclusive<u32>>) {
        let mut page = BitPage::new_zeroes();
        for range in ranges.iter() {
            page.insert_range(*range.start(), *range.end());
        }
        let items: Vec<_> = page.iter_ranges().collect();
        assert_eq!(items, ranges);
    }

    #[test]
    fn iter_ranges() {
        // basic
        check_iter_ranges(vec![]);
        check_iter_ranges(vec![0..=5]);
        check_iter_ranges(vec![0..=0, 5..=5, 10..=10]);
        check_iter_ranges(vec![0..=5, 12..=31]);
        check_iter_ranges(vec![12..=31]);
        check_iter_ranges(vec![71..=84]);
        check_iter_ranges(vec![273..=284]);
        check_iter_ranges(vec![0..=511]);

        // end of boundary
        check_iter_ranges(vec![511..=511]);
        check_iter_ranges(vec![500..=511]);
        check_iter_ranges(vec![400..=511]);
        check_iter_ranges(vec![0..=511]);

        // continuation ranges
        check_iter_ranges(vec![64..=127]);
        check_iter_ranges(vec![64..=127, 129..=135]);
        check_iter_ranges(vec![64..=135]);
        check_iter_ranges(vec![71..=135]);
        check_iter_ranges(vec![71..=435]);
    }

    #[test]
    fn union() {
        let a = BitPage::new_zeroes();
        let b = BitPage::from_iter([32, 400]);
        let c = BitPage::from_iter([32, 200]);
        let d = BitPage::from_iter([32, 200, 400]);

        assert_eq!(BitPage::union(&a, &b), b);
        assert_eq!(BitPage::union(&b, &a), b);
        assert_eq!(BitPage::union(&b, &c), d);
        assert_eq!(BitPage::union(&c, &b), d);
    }

    #[test]
    fn intersect() {
        let a = BitPage::new_zeroes();
        let b = BitPage::from_iter([32, 400]);
        let c = BitPage::from_iter([32, 200]);
        let d = BitPage::from_iter([32]);

        assert_eq!(BitPage::intersect(&a, &b), a);
        assert_eq!(BitPage::intersect(&b, &a), a);
        assert_eq!(BitPage::intersect(&b, &c), d);
        assert_eq!(BitPage::intersect(&c, &b), d);
    }

    #[test]
    fn symmetric_difference() {
        let a: BitPage = [0, 63, 64, 511].into_iter().collect();
        let b: BitPage = [63, 65, 256, 511].into_iter().collect();
        let result = BitPage::symmetric_difference(&a, &b);
        assert_eq!(result.iter().collect::<Vec<_>>(), [0, 64, 65, 256]);
        assert_eq!(result.len(), 4);
        assert!(BitPage::symmetric_difference(&a, &a).is_empty());
        assert_eq!(BitPage::symmetric_difference(&a, &BitPage::new_zeroes()), a);
    }

    #[test]
    fn subtract() {
        let a = BitPage::new_zeroes();
        let b = BitPage::from_iter([32, 400]);
        let c = BitPage::from_iter([32, 200]);
        let d = BitPage::from_iter([400]);
        let e = BitPage::from_iter([200]);

        assert_eq!(BitPage::subtract(&a, &b), a);
        assert_eq!(BitPage::subtract(&b, &a), b);
        assert_eq!(BitPage::subtract(&b, &c), d);
        assert_eq!(BitPage::subtract(&c, &b), e);
    }

    #[test]
    fn hash_and_eq() {
        let mut page1 = BitPage::new_zeroes();
        let mut page2 = BitPage::new_zeroes();
        let mut page3 = BitPage::new_zeroes();

        page1.insert(12);
        page1.insert(300);

        page2.insert(300);
        page2.insert(12);
        page2.len();

        page3.insert(300);
        page3.insert(12);
        page3.insert(23);

        assert_eq!(page1, page2);
        assert_ne!(page1, page3);
        assert_ne!(page2, page3);

        let set = HashSet::from([page1]);
        assert!(set.contains(&page2));
        assert!(!set.contains(&page3));
    }

    #[test]
    fn intersects() {
        macro_rules! assert_intersects {
            ($lhs:path, $rhs:path, $expected:expr) => {
                assert_eq!($lhs.intersects_set(&$rhs), $expected);
                assert_eq!($rhs.intersects_set(&$lhs), $expected);
            };
        }

        let a = BitPage::new_zeroes();
        let b = BitPage::from_iter([32, 400]);
        let c = BitPage::from_iter([400]);
        let d = BitPage::from_iter([401]);

        assert_intersects!(a, b, false);
        assert_intersects!(a, c, false);
        assert_intersects!(a, d, false);

        assert_intersects!(b, c, true);
        assert_intersects!(b, d, false);

        assert_intersects!(c, d, false);
    }

    #[test]
    fn is_subset() {
        let a = BitPage::new_zeroes();
        let b = BitPage::from_iter([32, 400]);
        let c = BitPage::from_iter([32]);
        let d = BitPage::from_iter([32, 200, 400]);
        let e = BitPage::from_iter([32, 300]);
        let f = BitPage::from_iter([32, 200, 300]);

        assert!(a.is_subset(&a));
        assert!(a.is_subset(&b));
        assert!(a.is_subset(&c));
        assert!(a.is_subset(&d));

        // self subset check
        assert!(b.is_subset(&b));
        assert!(c.is_subset(&c));
        assert!(d.is_subset(&d));
        assert!(e.is_subset(&e));
        assert!(f.is_subset(&f));

        // is subset where len a < len b
        assert!(c.is_subset(&b));
        assert!(c.is_subset(&d));
        assert!(b.is_subset(&d));

        // Fails via len a > len b
        assert!(!b.is_subset(&c));
        assert!(!d.is_subset(&b));
        assert!(!d.is_subset(&c));
        assert!(!b.is_subset(&a));

        // Fails via bitwise check (len a <= len b)
        assert!(!b.is_subset(&e));
        assert!(!e.is_subset(&b));
        assert!(!b.is_subset(&f));
    }

    #[test]
    fn intersection_len() {
        let a = BitPage::new_zeroes();
        let b = BitPage::from_iter([32, 400]);
        let c = BitPage::from_iter([32, 200]);
        let d = BitPage::from_iter([32]);

        assert_eq!(a.intersection_len(&b), 0);
        assert_eq!(b.intersection_len(&a), 0);

        assert_eq!(b.intersection_len(&c), 1);
        assert_eq!(c.intersection_len(&b), 1);
        assert_eq!(b.intersection_len(&d), 1);
        assert_eq!(d.intersection_len(&b), 1);

        assert_eq!(b.intersection_len(&b), 2);
    }

    #[cfg(feature = "std")]
    #[test]
    fn union_in_place() {
        let empty = BitPage::new_zeroes();
        let b = BitPage::from_iter([0, 32, 63, 64, 400, 511]);
        let c = BitPage::from_iter([32, 64, 200, 300]);
        let d = BitPage::from_iter([0, 32, 63, 64, 200, 300, 400, 511]);

        // Empty into empty.
        let mut p = BitPage::new_zeroes();
        assert_eq!(p.union_in_place(&empty), 0);
        assert_eq!(p, empty);
        assert_eq!(p.len(), 0);

        // Non-empty into empty (fast path).
        let mut p = BitPage::new_zeroes();
        assert_eq!(p.union_in_place(&b), b.len());
        assert_eq!(p, b);
        assert_eq!(p.len(), b.len());

        // Empty into non-empty.
        assert_eq!(p.union_in_place(&empty), 0);
        assert_eq!(p, b);
        assert_eq!(p.len(), b.len());

        // Overlapping union across multiple elements.
        assert_eq!(p.union_in_place(&c), 2);
        assert_eq!(p, d);
        assert_eq!(p.len(), d.len());

        // Idempotent when all bits are already present.
        assert_eq!(p.union_in_place(&c), 0);
        assert_eq!(p.union_in_place(&d), 0);
        assert_eq!(p, d);
        assert_eq!(p.len(), d.len());

        // Disjoint union.
        let mut p = BitPage::from_iter([1, 65]);
        let other = BitPage::from_iter([2, 129, 511]);
        assert_eq!(p.union_in_place(&other), 3);
        assert_eq!(p, BitPage::from_iter([1, 2, 65, 129, 511]));
        assert_eq!(p.len(), 5);

        // Union with a full page.
        let ones = BitPage::new_ones();
        let expected_added = 512 - p.len();
        assert_eq!(p.union_in_place(&ones), expected_added);
        assert_eq!(p, ones);
        assert_eq!(p.len(), 512);
    }

    #[cfg(feature = "std")]
    #[test]
    fn masked_range() {
        fn expected_masked(page: &BitPage, first: u32, last: u32) -> BitPage {
            let mut range = BitPage::new_zeroes();
            for i in first..=last {
                range.insert(i);
            }
            BitPage::intersect(page, &range)
        }

        let sparse =
            BitPage::from_iter([0, 1, 15, 32, 63, 64, 65, 127, 128, 255, 256, 345, 510, 511]);
        let pages = [BitPage::new_zeroes(), sparse, BitPage::new_ones()];

        for page in &pages {
            for (first, last) in [
                (0, 0),
                (63, 63),
                (64, 64),
                (511, 511),
                (0, 1),
                (1, 15),
                (5, 63),
                (0, 63),
                (0, 64),
                (63, 64),
                (64, 67),
                (69, 72),
                (69, 127),
                (63, 128),
                (32, 345),
                (0, 511),
                (512 + 32, 512 + 345),
                (1024, 1024 + 511),
            ] {
                let got = page.masked_range(first, last);
                let expected = expected_masked(page, first, last);
                assert_eq!(got, expected, "range ({first}, {last})");
                assert_eq!(got.len(), expected.len(), "len for range ({first}, {last})");
                assert_eq!(
                    page.has_bits_in_range(first, last),
                    !expected.is_empty(),
                    "has_bits_in_range ({first}, {last})"
                );

                // Verify union_range_from into both an empty page and a pre-populated page.
                let mut into_empty = BitPage::new_zeroes();
                let added = into_empty.union_range_from(page, first, last);
                assert_eq!(added, expected.len(), "added empty ({first}, {last})");
                assert_eq!(
                    into_empty, expected,
                    "union_range_from empty ({first}, {last})"
                );
                assert_eq!(into_empty.len(), expected.len());

                let seed = BitPage::from_iter([0, 32, 64, 128, 256, 511]);
                let mut into_seed = seed.clone();
                let expected_seed = BitPage::union(&seed, &expected);
                let added = into_seed.union_range_from(page, first, last);
                assert_eq!(added, expected_seed.len() - seed.len());
                assert_eq!(into_seed, expected_seed);
                assert_eq!(into_seed.len(), expected_seed.len());
            }
        }
    }

    #[test]
    fn intersect_and_subtract_in_place() {
        let empty = BitPage::new_zeroes();
        let a = BitPage::from_iter([0, 32, 63, 64, 400, 511]);
        let b = BitPage::from_iter([32, 64, 200, 300]);

        // intersect_in_place: subset (no-op fast path)
        let mut p = BitPage::from_iter([32, 64]);
        assert_eq!(p.intersect_in_place(&a), 0);
        assert_eq!(p, BitPage::from_iter([32, 64]));
        assert_eq!(p.len(), 2);

        // intersect_in_place: partial overlap
        let mut p = a.clone();
        assert_eq!(p.intersect_in_place(&b), 4);
        assert_eq!(p, BitPage::intersect(&a, &b));
        assert_eq!(p.len(), 2);

        // intersect_in_place: disjoint / empty
        assert_eq!(p.intersect_in_place(&empty), 2);
        assert_eq!(p, empty);
        assert_eq!(p.len(), 0);

        // subtract_in_place: disjoint (no-op fast path)
        let mut p = BitPage::from_iter([1, 65]);
        assert_eq!(p.subtract_in_place(&a), 0);
        assert_eq!(p, BitPage::from_iter([1, 65]));
        assert_eq!(p.len(), 2);

        // subtract_in_place: partial overlap
        let mut p = a.clone();
        assert_eq!(p.subtract_in_place(&b), 2);
        assert_eq!(p, BitPage::subtract(&a, &b));
        assert_eq!(p.len(), 4);

        // subtract_in_place: self - self
        assert_eq!(p.subtract_in_place(&a), 4);
        assert_eq!(p, empty);
        assert_eq!(p.len(), 0);
    }
}
