//! Point projection.

use super::{
    cleartype::ClearType,
    graphics::{CoordAxis, GraphicsState},
    math,
};
use raw::types::{F26Dot6, Point};

const ONE: i32 = 0x4000;
const NEARLY_PARALLEL: i32 = 0x3FFE;
const MIN_DOT: i32 = 0x400;

/// Classic keeps the 2.14 freedom vector and divides at each move.
/// Enhanced precomputes the 16.16 multiplier for each axis.
#[derive(Copy, Clone, Debug)]
pub struct MoveVector {
    pub components: Point<i32>,
    divisor: Option<i32>,
}

impl MoveVector {
    pub fn classic(freedom: Point<i32>, dot: i32) -> Self {
        Self {
            components: freedom,
            divisor: Some(if dot.abs() < MIN_DOT { ONE } else { dot }),
        }
    }

    // Compute_Funcs in FreeType 2.14.3:
    // <https://github.com/freetype/freetype/blob/VER-2-14-3/src/truetype/ttinterp.c#L2107-L2145>
    fn enhanced(freedom: Point<i32>, dot: i32) -> Self {
        let components = if dot >= NEARLY_PARALLEL {
            freedom.map(|v| v * 4)
        } else if dot.abs() < MIN_DOT {
            Point::new(0, 0)
        } else {
            freedom.map(|v| v * 0x10000 / dot)
        };
        Self {
            components,
            divisor: None,
        }
    }

    #[inline]
    pub fn scale(self, distance: F26Dot6, component: i32) -> F26Dot6 {
        F26Dot6::from_bits(match self.divisor {
            Some(dot) => math::mul_div(distance.to_bits(), component, dot),
            None => math::mul(distance.to_bits(), component),
        })
    }
}

impl GraphicsState<'_> {
    /// Updates cached state that is derived from projection vectors.
    pub fn update_projection_state(&mut self) {
        let fv = self.freedom_vector;
        let pv = self.proj_vector;
        let (movement, aligned) = match self.cleartype.mode {
            ClearType::Classic => {
                // Preserve the original axis shortcuts and truncation.
                let dot = if fv.x == ONE {
                    pv.x
                } else if fv.y == ONE {
                    pv.y
                } else {
                    (pv.x * fv.x + pv.y * fv.y) >> 14
                };
                (MoveVector::classic(fv, dot), dot == ONE)
            }
            ClearType::Enhanced => {
                let dot = (pv.x * fv.x + pv.y * fv.y + 0x2000) >> 14;
                (MoveVector::enhanced(fv, dot), dot >= NEARLY_PARALLEL)
            }
        };
        self.move_vector = movement;
        self.proj_axis = CoordAxis::Both;
        if self.proj_vector.x == ONE {
            self.proj_axis = CoordAxis::X;
        } else if self.proj_vector.y == ONE {
            self.proj_axis = CoordAxis::Y;
        }
        self.dual_proj_axis = CoordAxis::Both;
        if self.dual_proj_vector.x == ONE {
            self.dual_proj_axis = CoordAxis::X;
        } else if self.dual_proj_vector.y == ONE {
            self.dual_proj_axis = CoordAxis::Y;
        }
        self.freedom_axis = CoordAxis::Both;
        if aligned {
            if self.freedom_vector.x == ONE {
                self.freedom_axis = CoordAxis::X;
            } else if self.freedom_vector.y == ONE {
                self.freedom_axis = CoordAxis::Y;
            }
        }
    }

    /// Computes the projection of vector given by (v1 - v2) along the
    /// current projection vector.
    #[inline(always)]
    pub fn project(&self, v1: Point<F26Dot6>, v2: Point<F26Dot6>) -> F26Dot6 {
        match self.proj_axis {
            // <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L2431>
            CoordAxis::X => v1.x - v2.x,
            // <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L2461>
            CoordAxis::Y => v1.y - v2.y,
            CoordAxis::Both => {
                // <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L2373>
                let dx = v1.x - v2.x;
                let dy = v1.y - v2.y;
                F26Dot6::from_bits(dot14(
                    dx.to_bits(),
                    dy.to_bits(),
                    self.proj_vector.x,
                    self.proj_vector.y,
                ))
            }
        }
    }

    /// Computes the projection of vector given by (v1 - v2) along the
    /// current dual projection vector.
    #[inline(always)]
    pub fn dual_project(&self, v1: Point<F26Dot6>, v2: Point<F26Dot6>) -> F26Dot6 {
        match self.dual_proj_axis {
            // <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L2431>
            CoordAxis::X => v1.x - v2.x,
            // <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L2461>
            CoordAxis::Y => v1.y - v2.y,
            CoordAxis::Both => {
                // https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L2402
                let dx = v1.x - v2.x;
                let dy = v1.y - v2.y;
                F26Dot6::from_bits(dot14(
                    dx.to_bits(),
                    dy.to_bits(),
                    self.dual_proj_vector.x,
                    self.dual_proj_vector.y,
                ))
            }
        }
    }

    /// Computes the projection of vector given by (v1 - v2) along the
    /// current dual projection vector for unscaled points.
    #[inline(always)]
    pub fn dual_project_unscaled(&self, v1: Point<i32>, v2: Point<i32>) -> i32 {
        match self.dual_proj_axis {
            // <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L2431>
            CoordAxis::X => v1.x - v2.x,
            // <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L2461>
            CoordAxis::Y => v1.y - v2.y,
            CoordAxis::Both => {
                // https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L2402
                let dx = v1.x - v2.x;
                let dy = v1.y - v2.y;
                dot14(dx, dy, self.dual_proj_vector.x, self.dual_proj_vector.y)
            }
        }
    }
}

/// Dot product for vectors in 2.14 fixed point.
fn dot14(ax: i32, ay: i32, bx: i32, by: i32) -> i32 {
    let mut v1 = ax as i64 * bx as i64;
    let v2 = ay as i64 * by as i64;
    v1 += v2;
    v1 += 0x2000 + (v1 >> 63);
    (v1 >> 14) as i32
}

#[cfg(test)]
mod tests {
    use super::{super::math, CoordAxis, F26Dot6, GraphicsState, Point};

    #[test]
    fn enhanced_precomputes_the_move_vector() {
        let mut state = GraphicsState {
            freedom_vector: Point::new(11585, 11585),
            proj_vector: Point::new(14654, 7327),
            ..Default::default()
        };
        state.cleartype.mode = super::ClearType::Enhanced;
        state.update_projection_state();
        // The rounded dot product is 15543. Truncating the multiplier
        // before scaling gives 320, while a single mul_div gives 321.
        let movement = state.move_vector;
        assert_eq!(movement.components, Point::new(48847, 48847));
        let distance = F26Dot6::from_bits(430);
        assert_eq!(
            movement.scale(distance, movement.components.x).to_bits(),
            320
        );

        state.freedom_vector = Point::new(0x4000, 0);
        state.proj_vector = Point::new(0x3FFE, 256);
        state.update_projection_state();
        assert_eq!(state.freedom_axis, CoordAxis::X);
        assert_eq!(state.move_vector.components, Point::new(0x10000, 0));
    }

    #[test]
    fn project_one_axis() {
        let mut state = GraphicsState {
            proj_vector: math::normalize14(1, 0),
            ..Default::default()
        };
        state.update_projection_state();
        assert_eq!(state.proj_axis, CoordAxis::X);
        assert_eq!(state.proj_vector, Point::new(0x4000, 0));
        let cases = &[
            (Point::new(0, 0), Point::new(0, 0), 0),
            (Point::new(100, 100), Point::new(0, 0), 100),
            (Point::new(42, 100), Point::new(100, 0), -58),
            (Point::new(0, 0), Point::new(100, 100), -100),
        ];
        test_project_cases(&state, cases);
    }

    #[test]
    fn project_both_axes() {
        let mut state = GraphicsState {
            proj_vector: math::normalize14(0x4000, 0x4000),
            ..Default::default()
        };
        state.update_projection_state();
        assert_eq!(state.proj_axis, CoordAxis::Both);
        let cases = &[
            (Point::new(0, 0), Point::new(0, 0), 0),
            (Point::new(100, 100), Point::new(0, 0), 141),
            (Point::new(42, 100), Point::new(100, 0), 30),
            (Point::new(0, 0), Point::new(100, 100), -141),
        ];
        test_project_cases(&state, cases);
    }

    fn test_project_cases(state: &GraphicsState, cases: &[(Point<i32>, Point<i32>, i32)]) {
        for (v1, v2, expected) in cases.iter().copied() {
            let v1 = v1.map(F26Dot6::from_bits);
            let v2 = v2.map(F26Dot6::from_bits);
            let result = state.project(v1, v2).to_bits();
            assert_eq!(
                result, expected,
                "project({v1:?}, {v2:?}) = {result} (expected {expected})"
            );
        }
    }
}
