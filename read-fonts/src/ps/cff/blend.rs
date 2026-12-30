//! Support for the dictionary and charstring blend operator.

use font_types::{BigEndian, F2Dot14, Fixed};
use smallvec::SmallVec;

use crate::model::Error;
use crate::tables::variations::{ItemVariationData, ItemVariationStore};

/// The number of active regions that are stored without allocation.
///
/// A font with a weight and a width axis has up to 8 regions. One whose
/// glyphs are parts for variable composites has many more axes and regions,
/// but each use of a part leaves most of the axes at zero: with 16 such axes
/// and a weight axis, up to 33 regions are active.
const INLINE_ACTIVE_REGIONS: usize = 64;

/// A region with a non-zero scalar.
#[derive(Copy, Clone)]
pub(crate) struct ActiveRegion {
    /// Position of the region in the list of the active variation data.
    pub index: u16,
    pub scalar: Fixed,
}

/// State for processing the blend operator for DICTs and charstrings.
///
/// A charstring may blend large numbers of elements, so the scalars of the
/// regions are computed once for each variation store index rather than for
/// each blend: when the first blend asks for them.
///
/// Only the non-zero scalars are kept, each with the position of its region,
/// so that a blend can pass over the other regions without looking at them:
/// in a font with many axes, most scalars are zero. The
/// `INLINE_ACTIVE_REGIONS` constant determines how many are kept without
/// allocation (currently 64).
///
/// See <https://learn.microsoft.com/en-us/typography/opentype/spec/cff2charstr#45-variation-data-operators>
pub struct BlendState<'a> {
    store: ItemVariationStore<'a>,
    coords: &'a [F2Dot14],
    store_index: u16,
    // The following are dependent on the current `store_index`
    data: Option<ItemVariationData<'a>>,
    region_indices: &'a [BigEndian<u16>],
    active_regions: SmallVec<[ActiveRegion; INLINE_ACTIVE_REGIONS]>,
    has_active_regions: bool,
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
            active_regions: SmallVec::new(),
            has_active_regions: false,
        };
        state.update_variation_data()?;
        Ok(state)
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

    /// Returns the regions with a non-zero scalar, in order.
    ///
    /// The scalars are computed by the first call that follows a change of
    /// the variation store index, so a charstring or DICT that does not
    /// blend never pays for them.
    pub(crate) fn active_regions(&mut self) -> Result<&[ActiveRegion], Error> {
        if !self.has_active_regions {
            self.active_regions.clear();
            let regions = self.store.variation_region_list()?.variation_regions();
            for (position, region_ix) in self.region_indices.iter().enumerate() {
                let scalar = regions
                    .get(region_ix.get() as usize)
                    .map_err(|_| Error::Malformed)?
                    .compute_scalar(self.coords);
                if scalar != Fixed::ZERO {
                    self.active_regions.push(ActiveRegion {
                        index: position as u16,
                        scalar,
                    });
                }
            }
            self.has_active_regions = true;
        }
        Ok(&self.active_regions)
    }

    fn update_variation_data(&mut self) -> Result<(), Error> {
        self.data = None;
        self.region_indices = &[];
        self.has_active_regions = false;
        let store = &self.store;
        let variation_data = store.item_variation_data();
        let data = variation_data
            .get(self.store_index as usize)
            .ok_or(Error::Malformed)??;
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
        let header_len = 8 + 4 * region_indices.len() as u32;
        let region_list_len = 4 + 6 * regions.len() as u32;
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
        buf = buf.push(1u16).push(regions.len() as u16);
        for coord in regions.iter().flatten() {
            buf = buf.push(F2Dot14::from_f32(*coord));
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

    fn active_regions(state: &mut BlendState) -> Vec<(u16, Fixed)> {
        state
            .active_regions()
            .unwrap()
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
        let mut state = BlendState::new(ivs, &coords, 0).unwrap();
        let half = Fixed::from_f64(0.5);
        assert_eq!(
            active_regions(&mut state),
            [(0, half), (2, Fixed::ONE)],
            "the region on the other side of the axis has no effect"
        );
        // Asking again gives the same
        assert_eq!(active_regions(&mut state), [(0, half), (2, Fixed::ONE)]);
        // ... and every region still has a scalar
        let scalars: Vec<_> = state.scalars().unwrap().map(Result::unwrap).collect();
        assert_eq!(scalars, [half, Fixed::ZERO, Fixed::ONE]);
    }

    #[test]
    fn active_regions_past_inline_capacity() {
        // More active regions than are stored inline
        let count = INLINE_ACTIVE_REGIONS as u16 * 2 + 1;
        let indices: Vec<u16> = (0..count).map(|i| i % 2).collect();
        let buf = make_ivs(&[[0.0, 1.0, 1.0], [0.0, 0.5, 1.0]], &[&indices]);
        let ivs = ItemVariationStore::read(FontData::new(buf.data())).unwrap();
        let coords = [F2Dot14::from_f32(0.25)];
        let mut state = BlendState::new(ivs, &coords, 0).unwrap();
        let expected: Vec<_> = (0..count)
            .map(|i| (i, Fixed::from_f64(if i % 2 == 0 { 0.25 } else { 0.5 })))
            .collect();
        assert_eq!(active_regions(&mut state), expected);
    }

    #[test]
    fn active_regions_follow_store_index() {
        let regions = [[0.0, 1.0, 1.0], [-1.0, -1.0, 0.0], [0.0, 0.5, 1.0]];
        let buf = make_ivs(&regions, &[&[0], &[1, 2, 0], &[1]]);
        let ivs = ItemVariationStore::read(FontData::new(buf.data())).unwrap();
        let coords = [F2Dot14::from_f32(1.0)];
        let mut state = BlendState::new(ivs, &coords, 0).unwrap();
        assert_eq!(active_regions(&mut state), [(0, Fixed::ONE)]);
        state.set_store_index(1).unwrap();
        assert_eq!(state.region_count().unwrap(), 3);
        // Regions are numbered by their position in the variation data
        assert_eq!(active_regions(&mut state), [(2, Fixed::ONE)]);
        state.set_store_index(2).unwrap();
        assert_eq!(active_regions(&mut state), []);
        state.set_store_index(0).unwrap();
        assert_eq!(active_regions(&mut state), [(0, Fixed::ONE)]);
        assert!(state.set_store_index(3).is_err());
    }

    #[test]
    fn missing_region_fails_when_asked_for() {
        // The second variation data names a region that does not exist
        let buf = make_ivs(&[[0.0, 1.0, 1.0]], &[&[0], &[0, 1]]);
        let ivs = ItemVariationStore::read(FontData::new(buf.data())).unwrap();
        let coords = [F2Dot14::from_f32(1.0)];
        let mut state = BlendState::new(ivs, &coords, 1).unwrap();
        assert!(matches!(state.active_regions(), Err(Error::Malformed)));
        assert!(state.scalars().unwrap().any(|scalar| scalar.is_err()));
        // The other variation data is not affected
        state.set_store_index(0).unwrap();
        assert_eq!(active_regions(&mut state), [(0, Fixed::ONE)]);
    }
}
