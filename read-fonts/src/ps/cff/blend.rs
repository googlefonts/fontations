//! Support for the dictionary and charstring blend operator.

use alloc::sync::Arc;
use font_types::{BigEndian, F2Dot14, Fixed};
use smallvec::SmallVec;

use super::stack::Stack;
use crate::model::Error;
use crate::tables::variations::{ItemVariationData, ItemVariationStore, VariationRegion};

/// The number of active regions that are stored without allocation.
///
/// A font with a weight and a width axis has up to 8 regions. One whose
/// glyphs are parts for variable composites has many more axes and regions,
/// but each use of a part leaves most of the axes at zero: with 16 such axes
/// and a weight axis, up to 33 regions are active.
const INLINE_ACTIVE_REGIONS: usize = 64;

/// The axes that the regions of a variation store depend on.
///
/// In a font with many axes, most regions depend on one or two of them. With
/// this, finding the scalar of such a region reads those axes only.
#[derive(Clone)]
pub struct RegionAxes(Arc<[[u16; 2]]>);

impl RegionAxes {
    /// Fills the second place for a region that depends on one axis, and
    /// both for one that depends on none.
    const NONE: u16 = u16::MAX;
    /// Fills both places for a region that depends on more than two axes.
    const MANY: u16 = u16::MAX - 1;

    /// Finds the axes for all regions of the store.
    ///
    /// Returns `None` if the store has so few axes that this would not help.
    pub fn new(store: &ItemVariationStore) -> Option<Self> {
        let list = store.variation_region_list().ok()?;
        if list.axis_count() <= 2 || list.axis_count() >= Self::MANY {
            return None;
        }
        let axes_of = |region: Result<VariationRegion, _>| {
            let Ok(region) = region else {
                return [Self::MANY; 2];
            };
            let mut result = [Self::NONE; 2];
            for (i, axis) in region.active_axes().enumerate() {
                match result.get_mut(i) {
                    Some(place) => *place = axis as u16,
                    None => return [Self::MANY; 2],
                }
            }
            result
        };
        Some(Self(list.variation_regions().iter().map(axes_of).collect()))
    }
}

/// A region with a non-zero scalar.
#[derive(Copy, Clone)]
pub(crate) struct ActiveRegion {
    /// Position of the region in the list of the active variation data.
    pub index: u16,
    pub scalar: Fixed,
}

/// The regions with a non-zero scalar, in order.
pub(crate) type ActiveRegions = SmallVec<[ActiveRegion; INLINE_ACTIVE_REGIONS]>;

/// State for processing the blend operator for DICTs and charstrings.
///
/// This selects the variation data that the operator reads. It is passed
/// by value, also for the charstrings and DICTs that never blend, so it
/// does not hold the scalars of the regions: those belong to the
/// evaluation of one charstring or DICT.
///
/// See <https://learn.microsoft.com/en-us/typography/opentype/spec/cff2charstr#45-variation-data-operators>
pub struct BlendState<'a> {
    store: ItemVariationStore<'a>,
    coords: &'a [F2Dot14],
    store_index: u16,
    // The following are dependent on the current `store_index`
    data: Option<ItemVariationData<'a>>,
    region_indices: &'a [BigEndian<u16>],
    region_axes: &'a [[u16; 2]],
}

impl<'a> BlendState<'a> {
    pub fn new(
        store: ItemVariationStore<'a>,
        coords: &'a [F2Dot14],
        store_index: u16,
    ) -> Result<Self, Error> {
        let mut state = Self {
            store,
            coords,
            store_index,
            data: None,
            region_indices: &[],
            region_axes: &[],
        };
        state.update_variation_data()?;
        Ok(state)
    }

    /// Uses the given axes, which must be those of the regions of the same
    /// store.
    pub fn with_region_axes(mut self, region_axes: Option<&'a RegionAxes>) -> Self {
        self.region_axes = region_axes.map(|axes| &*axes.0).unwrap_or_default();
        self
    }

    /// Sets the active variation store index.
    ///
    /// This should be called with the operand of the `vsindex` operator
    /// for both DICTs and charstrings.
    pub fn set_store_index(&mut self, store_index: u16) -> Result<(), Error> {
        if self.store_index != store_index {
            self.store_index = store_index;
            self.update_variation_data()?;
        }
        Ok(())
    }

    /// Returns the number of variation regions for the currently active
    /// variation store index.
    pub fn region_count(&self) -> Result<usize, Error> {
        Ok(self.region_indices.len())
    }

    /// Returns an iterator yielding scalars for each variation region of
    /// the currently active variation store index.
    pub fn scalars(&self) -> Result<impl Iterator<Item = Result<Fixed, Error>> + '_, Error> {
        Ok(self
            .region_indices
            .iter()
            .map(|region_ix| self.region_scalar(region_ix.get())))
    }

    /// Replaces the content of `active_regions` with the regions that have
    /// a non-zero scalar, in order.
    pub(crate) fn active_regions(&self, active_regions: &mut ActiveRegions) -> Result<(), Error> {
        active_regions.clear();
        let regions = self.store.variation_region_list()?.variation_regions();
        for (position, region_ix) in self.region_indices.iter().enumerate() {
            let region_ix = region_ix.get() as usize;
            let region = regions.get(region_ix).map_err(|_| Error::Malformed)?;
            let scalar = match self.region_axes.get(region_ix) {
                Some(axes) if axes[0] != RegionAxes::MANY => {
                    let axes = axes.iter().copied();
                    let axes = axes.take_while(|axis| *axis != RegionAxes::NONE);
                    region.compute_scalar_for_axes(self.coords, axes)
                }
                _ => region.compute_scalar(self.coords),
            };
            if scalar != Fixed::ZERO {
                active_regions.push(ActiveRegion {
                    index: position as u16,
                    scalar,
                });
            }
        }
        Ok(())
    }

    fn update_variation_data(&mut self) -> Result<(), Error> {
        self.data = None;
        self.region_indices = &[];
        let store = &self.store;
        let variation_data = store.item_variation_data();
        let data = variation_data
            .get(self.store_index as usize)
            .ok_or(Error::Malformed)??;
        // The scalars are computed when a blend asks for them, but a store
        // without a readable region list is rejected here.
        store.variation_region_list()?;
        self.region_indices = data.region_indexes();
        self.data = Some(data);
        Ok(())
    }

    fn region_scalar(&self, index: u16) -> Result<Fixed, Error> {
        Ok(self
            .store
            .variation_region_list()?
            .variation_regions()
            .get(index as usize)
            .map_err(|_| Error::Malformed)?
            .compute_scalar(self.coords))
    }
}

/// Whether a [`Blender`] has the scalars of the active variation data.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Scalars {
    /// Not asked for yet.
    Pending,
    Ready,
    /// The variation data names a region that the store does not have.
    Failed,
}

/// Applies the blend operator for one charstring or DICT.
///
/// A charstring may blend large numbers of elements, so the scalars of the
/// regions are computed once rather than for each blend: by the first blend,
/// and again by the first blend that follows a change of the variation
/// store index. A charstring or DICT that does not blend never pays for
/// them.
///
/// Only the non-zero scalars are kept, each with the position of its region,
/// so that a blend can pass over the other regions without looking at them:
/// in a font with many axes, most scalars are zero. The
/// `INLINE_ACTIVE_REGIONS` constant determines how many are kept without
/// allocation (currently 64).
pub(crate) struct Blender<'a> {
    state: Option<BlendState<'a>>,
    /// Holds the regions of the active variation data if `scalars` is
    /// `Ready`.
    active_regions: ActiveRegions,
    scalars: Scalars,
}

impl<'a> Blender<'a> {
    pub(crate) fn new(state: Option<BlendState<'a>>) -> Self {
        Self {
            state,
            active_regions: SmallVec::new(),
            scalars: Scalars::Pending,
        }
    }

    /// Returns true if there is a blend state, which the operators for
    /// variations require.
    pub(crate) fn has_state(&self) -> bool {
        self.state.is_some()
    }

    /// Sets the active variation store index.
    ///
    /// This should be called with the operand of the `vsindex` operator
    /// for both DICTs and charstrings.
    pub(crate) fn set_store_index(&mut self, store_index: u16) -> Result<(), Error> {
        let state = self.state.as_mut().ok_or(Error::MissingResource)?;
        if state.store_index != store_index {
            // The scalars are those of the variation data that is replaced,
            // also if the new index turns out to be invalid.
            self.scalars = Scalars::Pending;
            state.set_store_index(store_index)?;
        }
        Ok(())
    }

    /// Applies the `blend` operator to the given stack.
    pub(crate) fn blend(&mut self, stack: &mut Stack) -> Result<(), Error> {
        let state = self.state.as_ref().ok_or(Error::MissingResource)?;
        let (active_regions, scalars) = (&mut self.active_regions, &mut self.scalars);
        stack.apply_blend(state.region_count()?, move || {
            // Moved, so that the list can be returned
            let active_regions = active_regions;
            if *scalars == Scalars::Pending {
                // A failure is kept, so that the blends that follow in a
                // DICT, which goes on after an error, do not try again.
                *scalars = Scalars::Failed;
                state.active_regions(active_regions)?;
                *scalars = Scalars::Ready;
            }
            if *scalars == Scalars::Ready {
                Ok(&active_regions[..])
            } else {
                Err(Error::Malformed)
            }
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{FontData, FontRead};
    use font_test_data::bebuffer::BeBuffer;

    #[test]
    fn example_blends() {
        // args are (coords, expected_scalars)
        example_test(&[-1.0], &[0.0, 1.0]);
        example_test(&[-0.25], &[0.5, 0.0]);
        example_test(&[-0.5], &[1.0, 0.0]);
        example_test(&[-0.75], &[0.5, 0.5]);
        example_test(&[0.0], &[0.0, 0.0]);
        example_test(&[0.5], &[0.0, 0.0]);
        example_test(&[1.0], &[0.0, 0.0]);
    }

    fn example_test(coords: &[f32], expected: &[f64]) {
        let scalars = example_scalars_for_coords(coords);
        let expected: Vec<_> = expected.iter().copied().map(Fixed::from_f64).collect();
        assert_eq!(scalars, expected);
    }

    fn example_scalars_for_coords(coords: &[f32]) -> Vec<Fixed> {
        let ivs = example_ivs();
        let coords: Vec<_> = coords
            .iter()
            .map(|coord| F2Dot14::from_f32(*coord))
            .collect();
        let blender = BlendState::new(ivs, &coords, 0).unwrap();
        blender.scalars().unwrap().map(|res| res.unwrap()).collect()
    }

    fn example_ivs() -> ItemVariationStore<'static> {
        // ItemVariationStore is at offset 18 in the CFF example table
        let ivs_data = &font_test_data::cff2::EXAMPLE[18..];
        ItemVariationStore::read(FontData::new(ivs_data)).unwrap()
    }

    /// Builds a store with one axis, the given regions as (start, peak, end),
    /// and one variation data for each list of region indices.
    fn make_ivs(regions: &[[f32; 3]], region_indices: &[&[u16]]) -> BeBuffer {
        make_ivs_with_axes(regions.iter().map(std::slice::from_ref), 1, region_indices)
    }

    /// As [`make_ivs`], with a (start, peak, end) for each axis of a region.
    fn make_ivs_with_axes<'a>(
        regions: impl ExactSizeIterator<Item = &'a [[f32; 3]]>,
        axis_count: u16,
        region_indices: &[&[u16]],
    ) -> BeBuffer {
        let header_len = 8 + 4 * region_indices.len() as u32;
        let region_list_len = 4 + 6 * axis_count as u32 * regions.len() as u32;
        let mut buf = BeBuffer::new()
            .push(1u16) // format
            .push(header_len) // variationRegionListOffset
            .push(region_indices.len() as u16); // itemVariationDataCount
        let mut data_offset = header_len + region_list_len;
        for indices in region_indices {
            buf = buf.push(data_offset);
            data_offset += 6 + 2 * indices.len() as u32;
        }
        // VariationRegionList
        buf = buf.push(axis_count).push(regions.len() as u16);
        for region in regions {
            assert_eq!(region.len(), axis_count as usize);
            for coord in region.iter().flatten() {
                buf = buf.push(F2Dot14::from_f32(*coord));
            }
        }
        // ItemVariationData, each without items
        for indices in region_indices {
            buf = buf
                .push(0u16) // itemCount
                .push(0u16) // wordDeltaCount
                .push(indices.len() as u16) // regionIndexCount
                .extend(indices.iter().copied());
        }
        buf
    }

    fn active_regions(state: &BlendState) -> Vec<(u16, Fixed)> {
        let mut regions = ActiveRegions::new();
        state.active_regions(&mut regions).unwrap();
        regions
            .iter()
            .map(|region| (region.index, region.scalar))
            .collect()
    }

    #[test]
    fn active_regions_leave_out_zero_scalars() {
        let regions = [[0.0, 1.0, 1.0], [-1.0, -1.0, 0.0], [0.0, 0.5, 1.0]];
        let buf = make_ivs(&regions, &[&[0, 1, 2]]);
        let ivs = ItemVariationStore::read(FontData::new(buf.data())).unwrap();
        let coords = [F2Dot14::from_f32(0.5)];
        let state = BlendState::new(ivs, &coords, 0).unwrap();
        let half = Fixed::from_f64(0.5);
        assert_eq!(
            active_regions(&state),
            [(0, half), (2, Fixed::ONE)],
            "the region on the other side of the axis has no effect"
        );
        // Asking again gives the same
        assert_eq!(active_regions(&state), [(0, half), (2, Fixed::ONE)]);
        // ... and every region still has a scalar
        let scalars: Vec<_> = state.scalars().unwrap().map(Result::unwrap).collect();
        assert_eq!(scalars, [half, Fixed::ZERO, Fixed::ONE]);
    }

    #[test]
    fn region_axes_do_not_change_scalars() {
        const OFF: [f32; 3] = [0.0; 3];
        const UP: [f32; 3] = [0.0, 1.0, 1.0];
        const DOWN: [f32; 3] = [-1.0, -1.0, 0.0];
        const MIDDLE: [f32; 3] = [0.25, 0.5, 0.75];
        // The peak is not within the range, so the axis has no effect
        const INVALID: [f32; 3] = [0.5, 0.25, 1.0];
        let regions = [
            [OFF, OFF, OFF, OFF],
            [UP, OFF, OFF, OFF],
            [OFF, OFF, OFF, DOWN],
            [OFF, UP, OFF, MIDDLE],
            [INVALID, OFF, DOWN, OFF],
            [UP, MIDDLE, OFF, DOWN],
            [UP, UP, MIDDLE, UP],
        ];
        let indices: Vec<u16> = (0..regions.len() as u16).rev().collect();
        let buf = make_ivs_with_axes(regions.iter().map(|region| &region[..]), 4, &[&indices]);
        let ivs = ItemVariationStore::read(FontData::new(buf.data())).unwrap();
        let region_axes = RegionAxes::new(&ivs).unwrap();
        const NONE: u16 = RegionAxes::NONE;
        const MANY: u16 = RegionAxes::MANY;
        assert_eq!(
            region_axes.0[..],
            [
                [NONE, NONE],
                [0, NONE],
                [3, NONE],
                [1, 3],
                [0, 2],
                [MANY, MANY],
                [MANY, MANY],
            ]
        );
        let values = [-1.0, -0.3, 0.0, 0.25, 0.4, 0.5, 0.7, 1.0].map(F2Dot14::from_f32);
        let mut most_active = 0;
        for i in 0..values.len().pow(4) {
            let coords: [_; 4] = std::array::from_fn(|axis| {
                values[i / values.len().pow(axis as u32) % values.len()]
            });
            // Missing coordinates are zero
            for coords in [&coords[..], &coords[..2]] {
                let plain = BlendState::new(ivs.clone(), coords, 0).unwrap();
                let expected = active_regions(&plain);
                let indexed = plain.with_region_axes(Some(&region_axes));
                assert_eq!(active_regions(&indexed), expected);
                most_active = most_active.max(expected.len());
            }
        }
        assert_eq!(most_active, 5);
    }

    #[test]
    fn no_region_axes_for_few_axes() {
        assert!(RegionAxes::new(&example_ivs()).is_none());
    }

    #[test]
    fn active_regions_past_inline_capacity() {
        // More active regions than are stored inline
        let count = INLINE_ACTIVE_REGIONS as u16 * 2 + 1;
        let indices: Vec<u16> = (0..count).map(|i| i % 2).collect();
        let buf = make_ivs(&[[0.0, 1.0, 1.0], [0.0, 0.5, 1.0]], &[&indices]);
        let ivs = ItemVariationStore::read(FontData::new(buf.data())).unwrap();
        let coords = [F2Dot14::from_f32(0.25)];
        let state = BlendState::new(ivs, &coords, 0).unwrap();
        let expected: Vec<_> = (0..count)
            .map(|i| (i, Fixed::from_f64(if i % 2 == 0 { 0.25 } else { 0.5 })))
            .collect();
        assert_eq!(active_regions(&state), expected);
    }

    #[test]
    fn active_regions_follow_store_index() {
        let regions = [[0.0, 1.0, 1.0], [-1.0, -1.0, 0.0], [0.0, 0.5, 1.0]];
        let buf = make_ivs(&regions, &[&[0], &[1, 2, 0], &[1]]);
        let ivs = ItemVariationStore::read(FontData::new(buf.data())).unwrap();
        let coords = [F2Dot14::from_f32(1.0)];
        let mut state = BlendState::new(ivs, &coords, 0).unwrap();
        assert_eq!(active_regions(&state), [(0, Fixed::ONE)]);
        state.set_store_index(1).unwrap();
        assert_eq!(state.region_count().unwrap(), 3);
        // Regions are numbered by their position in the variation data
        assert_eq!(active_regions(&state), [(2, Fixed::ONE)]);
        state.set_store_index(2).unwrap();
        assert_eq!(active_regions(&state), []);
        state.set_store_index(0).unwrap();
        assert_eq!(active_regions(&state), [(0, Fixed::ONE)]);
        assert!(state.set_store_index(3).is_err());
    }

    /// Pushes the operands and applies the blend operator.
    fn blend(blender: &mut Blender, stack: &mut Stack, operands: &[i32]) -> Result<(), Error> {
        for operand in operands {
            stack.push(*operand).unwrap();
        }
        blender.blend(stack)
    }

    #[test]
    fn blender_follows_store_index() {
        let regions = [[0.0, 1.0, 1.0], [-1.0, -1.0, 0.0], [0.0, 0.5, 1.0]];
        let buf = make_ivs(&regions, &[&[0], &[1, 2, 0]]);
        let ivs = ItemVariationStore::read(FontData::new(buf.data())).unwrap();
        let coords = [F2Dot14::from_f32(0.25)];
        let state = BlendState::new(ivs, &coords, 0).unwrap();
        let mut blender = Blender::new(Some(state));
        let mut stack = Stack::new();
        // One region with scalar 0.25. The second blend takes the result of
        // the first as its value.
        blend(&mut blender, &mut stack, &[10, 8, 1]).unwrap();
        blend(&mut blender, &mut stack, &[20, 1]).unwrap();
        // Three regions with scalars 0, 0.5 and 0.25
        blender.set_store_index(1).unwrap();
        blend(&mut blender, &mut stack, &[100, 1000, 6, 8, 1]).unwrap();
        // And the first again
        blender.set_store_index(0).unwrap();
        blend(&mut blender, &mut stack, &[2, 4, 1]).unwrap();
        // 10 + 8 * 0.25 + 20 * 0.25, 100 + 6 * 0.5 + 8 * 0.25, 2 + 4 * 0.25
        let values: Vec<_> = stack.fixed_values().collect();
        assert_eq!(values, [17.0, 105.0, 3.0].map(Fixed::from_f64));
    }

    #[test]
    fn blender_forgets_scalars_of_replaced_store_index() {
        let buf = make_ivs(&[[0.0, 1.0, 1.0]], &[&[0]]);
        let ivs = ItemVariationStore::read(FontData::new(buf.data())).unwrap();
        let coords = [F2Dot14::from_f32(1.0)];
        let state = BlendState::new(ivs, &coords, 0).unwrap();
        let mut blender = Blender::new(Some(state));
        let mut stack = Stack::new();
        blend(&mut blender, &mut stack, &[10, 8, 1]).unwrap();
        // There is no such variation data, which leaves no regions at all
        assert!(matches!(blender.set_store_index(1), Err(Error::Malformed)));
        blend(&mut blender, &mut stack, &[5, 1]).unwrap();
        let values: Vec<_> = stack.fixed_values().collect();
        assert_eq!(values, [18.0, 5.0].map(Fixed::from_f64));
    }

    #[test]
    fn blender_reports_missing_region_at_each_blend() {
        // The second variation data names a region that does not exist
        let buf = make_ivs(&[[0.0, 1.0, 1.0]], &[&[0], &[0, 1]]);
        let ivs = ItemVariationStore::read(FontData::new(buf.data())).unwrap();
        let coords = [F2Dot14::from_f32(1.0)];
        let state = BlendState::new(ivs, &coords, 1).unwrap();
        let mut blender = Blender::new(Some(state));
        let mut stack = Stack::new();
        // A blend of no values does not need the scalars
        blend(&mut blender, &mut stack, &[5, 0]).unwrap();
        assert_eq!(stack.len(), 1);
        // The others fail, each time
        for _ in 0..2 {
            stack.clear();
            assert!(matches!(
                blend(&mut blender, &mut stack, &[5, 1, 2, 1]),
                Err(Error::Malformed)
            ));
        }
        // The other variation data is not affected
        stack.clear();
        blender.set_store_index(0).unwrap();
        blend(&mut blender, &mut stack, &[5, 2, 1]).unwrap();
        assert_eq!(stack.pop_fixed().unwrap(), Fixed::from_i32(7));
    }

    #[test]
    fn blender_without_state() {
        let mut blender = Blender::new(None);
        let mut stack = Stack::new();
        assert!(!blender.has_state());
        assert!(matches!(
            blender.set_store_index(0),
            Err(Error::MissingResource)
        ));
        assert!(matches!(
            blend(&mut blender, &mut stack, &[5, 0]),
            Err(Error::MissingResource)
        ));
        // The operand was not consumed
        assert_eq!(stack.len(), 2);
    }

    #[test]
    fn unreadable_region_list_fails_at_once() {
        let mut data = make_ivs(&[[0.0, 1.0, 1.0]], &[&[0]]).data().to_vec();
        // Point the region list past the end of the store
        data[2..6].copy_from_slice(&0xFFFFu32.to_be_bytes());
        let ivs = ItemVariationStore::read(FontData::new(&data)).unwrap();
        let coords = [F2Dot14::from_f32(1.0)];
        assert!(BlendState::new(ivs, &coords, 0).is_err());
    }

    #[test]
    fn missing_region_fails_when_asked_for() {
        // The second variation data names a region that does not exist
        let buf = make_ivs(&[[0.0, 1.0, 1.0]], &[&[0], &[0, 1]]);
        let ivs = ItemVariationStore::read(FontData::new(buf.data())).unwrap();
        let coords = [F2Dot14::from_f32(1.0)];
        let mut state = BlendState::new(ivs, &coords, 1).unwrap();
        assert!(matches!(
            state.active_regions(&mut ActiveRegions::new()),
            Err(Error::Malformed)
        ));
        assert!(state.scalars().unwrap().any(|scalar| scalar.is_err()));
        // The other variation data is not affected
        state.set_store_index(0).unwrap();
        assert_eq!(active_regions(&state), [(0, Fixed::ONE)]);
    }
}
