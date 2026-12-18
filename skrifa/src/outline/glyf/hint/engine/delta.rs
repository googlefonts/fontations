//! Managing delta exceptions.
//!
//! Implements 6 instructions.
//!
//! See <https://learn.microsoft.com/en-us/typography/opentype/spec/tt_instructions#managing-exceptions>

use super::{super::graphics::CoordAxis, Engine, F26Dot6, HintErrorKind, OpResult};
use read_fonts::tables::glyf::bytecode::Opcode;

impl Engine<'_> {
    /// Delta exception P1, P2 and P3.
    ///
    /// DELTAP1[] (0x5D)
    /// DELTAP2[] (0x71)
    /// DELTAP3[] (0x72)
    ///
    /// Pops: n: number of pairs of exception specifications and points (uint32)
    ///       p1, arg1, p2, arg2, ..., pnn argn: n pairs of exception specifications
    ///             and points (pairs of uint32s)
    ///
    /// DELTAP moves the specified points at the size and by the
    /// amount specified in the paired argument. An arbitrary number of points
    /// and arguments can be specified.
    ///
    /// The only difference between the instructions is the bias added to the
    /// point adjustment.
    ///
    /// See <https://learn.microsoft.com/en-us/typography/opentype/spec/tt_instructions#delta-exception-p1>
    /// and <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L6509>
    pub(super) fn op_deltap(&mut self, opcode: Opcode) -> OpResult {
        let gs = &mut self.graphics;
        let pairs = self.value_stack.pop_delta_pairs()?;
        let Some(target) = delta_target(opcode, gs.ppem, gs.delta_base) else {
            return Ok(());
        };
        let point_count = gs.zp0().points.len();
        let back_compat = gs.backward_compatibility;
        let did_iup = gs.did_iup_x && gs.did_iup_y;
        for (point_ix, arg) in pairs {
            // Some fonts contain invalid DELTAP references. Ignore just
            // that pair unless the caller requested pedantic hinting.
            if point_ix >= point_count {
                if gs.is_pedantic {
                    return Err(HintErrorKind::InvalidPointIndex(point_ix));
                }
                continue;
            }
            if arg & 0xf0 == target {
                let distance = delta_distance(arg, gs.delta_shift);
                if back_compat {
                    if !did_iup
                        && ((gs.is_composite && gs.freedom_vector.y != 0)
                            || gs.zp0().is_touched(point_ix, CoordAxis::Y)?)
                    {
                        gs.move_point(gs.zp0, point_ix, distance)?;
                    }
                } else {
                    gs.move_point(gs.zp0, point_ix, distance)?;
                }
            }
        }
        Ok(())
    }

    /// Delta exception C1, C2 and C3.
    ///
    /// DELTAC1[] (0x73)
    /// DELTAC2[] (0x74)
    /// DELTAC3[] (0x75)
    ///
    /// Pops: n: number of pairs of exception specifications and CVT entry numbers (uint32)
    ///       c1, arg1, c2, arg2,..., cn, argn: (pairs of uint32s)
    ///
    /// DELTAC changes the value in each CVT entry specified at the size and
    /// by the amount specified in its paired argument.
    ///
    /// The only difference between the instructions is the bias added to the
    /// adjustment.
    ///
    /// See <https://learn.microsoft.com/en-us/typography/opentype/spec/tt_instructions#delta-exception-c1>
    /// and <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/truetype/ttinterp.c#L6604>
    pub(super) fn op_deltac(&mut self, opcode: Opcode) -> OpResult {
        let gs = &mut self.graphics;
        let pairs = self.value_stack.pop_delta_pairs()?;
        let Some(target) = delta_target(opcode, gs.ppem, gs.delta_base) else {
            return Ok(());
        };
        for (cvt_ix, arg) in pairs {
            if cvt_ix >= self.cvt.len() {
                if gs.is_pedantic {
                    return Err(HintErrorKind::InvalidCvtIndex(cvt_ix));
                }
                continue;
            }
            if arg & 0xf0 == target {
                let distance = delta_distance(arg, gs.delta_shift);
                self.cvt.set(cvt_ix, self.cvt.get(cvt_ix)? + distance)?;
            }
        }
        Ok(())
    }
}

// FreeType consumes the pairs at every size but checks indices only in
// the opcode's 16-ppem range, before matching each argument's high nibble.
// <https://github.com/freetype/freetype/blob/VER-2-14-3/src/truetype/ttinterp.c#L5931-L6078>
fn delta_target(opcode: Opcode, ppem: i32, base: u16) -> Option<i32> {
    let start = i32::from(base)
        + match opcode {
            Opcode::DELTAP2 | Opcode::DELTAC2 => 16,
            Opcode::DELTAP3 | Opcode::DELTAC3 => 32,
            _ => 0,
        };
    (start..start + 16)
        .contains(&ppem)
        .then(|| (ppem - start) << 4)
}

fn delta_distance(arg: i32, shift: u16) -> F26Dot6 {
    let mut steps = (arg & 0xf) - 8;
    if steps >= 0 {
        steps += 1;
    }
    F26Dot6::from_bits(steps << (6 - shift))
}

#[cfg(test)]
mod tests {
    use super::super::{super::zone::ZonePointer, HintErrorKind, MockEngine};
    use raw::{
        tables::glyf::bytecode::Opcode,
        types::{F26Dot6, Point},
    };

    #[test]
    fn deltap() {
        let mut mock = MockEngine::new();
        let mut engine = mock.engine();
        engine.graphics.backward_compatibility = false;
        engine.graphics.zp0 = ZonePointer::Glyph;
        let raw_ppem = 16;
        let raw_adjustment = 7;
        for (point_ix, (ppem_bias, opcode)) in [
            (0, Opcode::DELTAP1),
            (16, Opcode::DELTAP2),
            (32, Opcode::DELTAP3),
        ]
        .iter()
        .enumerate()
        {
            let ppem = raw_ppem + ppem_bias;
            engine.graphics.ppem = ppem;
            // packed ppem + adjustment entry
            let packed_ppem = raw_ppem - engine.graphics.delta_base as i32;
            engine
                .value_stack
                .push((packed_ppem << 4) | raw_adjustment)
                .unwrap();
            // point index
            engine.value_stack.push(point_ix as _).unwrap();
            // exception count
            engine.value_stack.push(1).unwrap();
            engine.op_deltap(*opcode).unwrap();
            let point = engine.graphics.zones[1].point(point_ix).unwrap();
            assert_eq!(point.map(F26Dot6::to_bits), Point::new(-8, 0));
        }
    }

    #[test]
    fn deltac() {
        let mut mock = MockEngine::new();
        let mut engine = mock.engine();
        let raw_ppem = 16;
        let raw_adjustment = 7;
        for (cvt_ix, (ppem_bias, opcode)) in [
            (0, Opcode::DELTAC1),
            (16, Opcode::DELTAC2),
            (32, Opcode::DELTAC3),
        ]
        .iter()
        .enumerate()
        {
            let ppem = raw_ppem + ppem_bias;
            engine.graphics.ppem = ppem;
            // packed ppem + adjustment entry
            let packed_ppem = raw_ppem - engine.graphics.delta_base as i32;
            engine
                .value_stack
                .push((packed_ppem << 4) | raw_adjustment)
                .unwrap();
            // cvt index
            engine.value_stack.push(cvt_ix as _).unwrap();
            // exception count
            engine.value_stack.push(1).unwrap();
            engine.op_deltac(*opcode).unwrap();
            let value = engine.cvt.get(cvt_ix).unwrap();
            assert_eq!(value.to_bits(), -8);
        }
    }

    fn run_delta(engine: &mut super::Engine<'_>, opcode: Opcode, stack: &[i32]) -> super::OpResult {
        for &value in stack {
            engine.value_stack.push(value).unwrap();
        }
        match opcode {
            Opcode::DELTAP1 => engine.op_deltap(opcode),
            Opcode::DELTAC1 => engine.op_deltac(opcode),
            _ => unreachable!(),
        }
    }

    // Negative counts once caused an unbounded loop.
    // <https://github.com/googlefonts/fontations/issues/1290>
    #[test]
    fn invalid_delta_counts() {
        for opcode in [Opcode::DELTAP1, Opcode::DELTAC1] {
            for count in [i32::MIN, -1, 2, i32::MAX] {
                let mut mock = MockEngine::new();
                let mut engine = mock.engine();
                engine.graphics.ppem = 16;
                engine.graphics.backward_compatibility = false;
                engine.graphics.zp0 = ZonePointer::Glyph;
                // One complete pair and a value below it.
                let stack = [42, 0x77, 0, count];
                run_delta(&mut engine, opcode, &stack).unwrap();
                assert_eq!(engine.value_stack.values(), &[42]);
                let adjusted = if opcode == Opcode::DELTAP1 {
                    engine.graphics.zp0().point(0).unwrap().x
                } else {
                    engine.cvt.get(0).unwrap()
                };
                assert_eq!(adjusted.to_bits(), -8);

                engine.value_stack.clear();
                engine.graphics.is_pedantic = true;
                engine.value_stack.is_pedantic = true;
                assert_eq!(
                    run_delta(&mut engine, opcode, &stack),
                    Err(HintErrorKind::ValueStackUnderflow)
                );
            }
        }
    }

    #[test]
    fn invalid_delta_indices() {
        for opcode in [Opcode::DELTAP1, Opcode::DELTAC1] {
            let mut mock = MockEngine::new();
            let mut engine = mock.engine();
            engine.graphics.ppem = 16;
            engine.graphics.backward_compatibility = false;
            engine.graphics.zp0 = ZonePointer::Glyph;
            let (index, error) = if opcode == Opcode::DELTAP1 {
                let len = engine.graphics.zp0().points.len();
                (len as i32, HintErrorKind::InvalidPointIndex(len))
            } else {
                let len = engine.cvt.len();
                (len as i32, HintErrorKind::InvalidCvtIndex(len))
            };
            // An invalid pair must not prevent a later valid adjustment.
            run_delta(&mut engine, opcode, &[0x77, 0, 0x77, index, 2]).unwrap();
            let adjusted = if opcode == Opcode::DELTAP1 {
                engine.graphics.zp0().point(0).unwrap().x
            } else {
                engine.cvt.get(0).unwrap()
            };
            assert_eq!(adjusted.to_bits(), -8);
            engine.graphics.is_pedantic = true;
            engine.value_stack.is_pedantic = true;
            // In range, check even a pair targeting another size.
            assert_eq!(
                run_delta(&mut engine, opcode, &[0x67, index, 1]),
                Err(error)
            );
            engine.graphics.ppem = 25;
            run_delta(&mut engine, opcode, &[0x77, index, 1]).unwrap();
            assert_eq!(engine.value_stack.len(), 0);
        }
    }
}
