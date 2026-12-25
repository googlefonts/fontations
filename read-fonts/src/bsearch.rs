//! Binary search that agrees with HarfBuzz when keys are repeated.

use core::cmp::Ordering;

/// The index to probe next in the nonempty range `lo..hi`.
///
/// This is HarfBuzz's `(min + max) / 2`, whose `max` is inclusive.
#[inline]
pub(crate) fn midpoint(lo: usize, hi: usize) -> usize {
    lo + (hi - lo - 1) / 2
}

/// Finds an index in `0..len` for which `compare`, which orders the item at
/// an index relative to the one sought, returns [`Ordering::Equal`].
///
/// This probes the same indices as HarfBuzz's `hb_bsearch_impl`. The standard
/// library's binary searches don't specify which of several matches they
/// return, but some fonts repeat keys that should be unique, and shaping them
/// like HarfBuzz requires finding the same record.
#[inline]
pub(crate) fn bsearch_by(len: usize, mut compare: impl FnMut(usize) -> Ordering) -> Option<usize> {
    let (mut lo, mut hi) = (0, len);
    while lo < hi {
        let mid = midpoint(lo, hi);
        match compare(mid) {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Some(mid),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `hb_bsearch_impl`, transliterated.
    fn reference(items: &[u32], key: u32) -> Option<usize> {
        let (mut min, mut max) = (0i32, items.len() as i32 - 1);
        while min <= max {
            let mid = (min + max) / 2;
            match key.cmp(&items[mid as usize]) {
                Ordering::Less => max = mid - 1,
                Ordering::Greater => min = mid + 1,
                Ordering::Equal => return Some(mid as usize),
            }
        }
        None
    }

    #[test]
    fn finds_the_same_index_as_harfbuzz() {
        // Every array of up to six items from 0..4, sorted or not.
        for len in 0..=6u32 {
            for code in 0..4u32.pow(len) {
                let items: Vec<u32> = (0..len).map(|i| code / 4u32.pow(i) % 4).collect();
                for key in 0..5 {
                    assert_eq!(
                        bsearch_by(items.len(), |i| items[i].cmp(&key)),
                        reference(&items, key),
                        "{key} in {items:?}"
                    );
                }
            }
        }
    }
}
