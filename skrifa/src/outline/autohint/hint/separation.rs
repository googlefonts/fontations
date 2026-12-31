//! Vertical separation of the dot of `i` and `j` from the glyph body.
//!
//! FreeType raises the dot of a dotted letter after the weak points have been
//! aligned, so that the gap between the dot and the contour beneath it is one
//! pixel. The step only applies to glyphs with a dot contour that does not
//! overlap the body horizontally, and only when the dot is no taller than
//! two-thirds of the lowercase height. This mirrors FreeType's
//! `af_glyph_hints_apply_vertical_separation_adjustments` for the `AF_ADJUST_UP`
//! entries of its adjustment database.
//!
//! See <https://gitlab.freedesktop.org/freetype/freetype/-/blob/57617782464411201ce7bbc93b086c1b4d7d84a5/src/autofit/aflatin.c#L3594>

use super::super::{
    metrics::{BlueZones, ScaledBlues},
    outline::Outline,
};

/// The minimum gap FreeType tries to keep between the dot and the body, in 26.6.
const MIN_GAP: i32 = 64;

/// Largest and smallest separation FreeType will apply, in 26.6 units.
const MAX_ADJUSTMENT: i32 = 66;
const MIN_ADJUSTMENT: i32 = -2;

/// Raises the dot of `i` or `j` so it is separated from the body beneath it.
///
/// Does nothing when the outline has no dot contour, when the dot overlaps the
/// body horizontally, when the dot is too tall to be an accent, or when the
/// lowercase blue zones needed for the height limit are missing.
pub(super) fn apply_dot_separation(outline: &mut Outline, blues: &ScaledBlues) {
    if outline.contours.len() < 2 {
        return;
    }
    let Some(height_limit) = accent_height_limit(blues) else {
        return;
    };
    let extrema = contour_y_extrema(outline);
    let Some(dot) = highest_contour(&extrema) else {
        return;
    };
    if !horizontally_overlaps_others(outline, dot) {
        return;
    }
    let (dot_min, dot_max) = extrema[dot];
    let dot_height = dot_max - dot_min;
    if dot_height > height_limit {
        return;
    }
    let mut min_distance = MIN_GAP;
    for (ix, &(min_y, max_y)) in extrema.iter().enumerate() {
        if ix == dot {
            continue;
        }
        let distance = dot_min - max_y;
        if distance < MIN_GAP && distance < min_distance && min_y < dot_min {
            min_distance = distance;
        }
    }
    let adjustment = MIN_GAP - min_distance;
    if adjustment == 0 || !(MIN_ADJUSTMENT..=MAX_ADJUSTMENT).contains(&adjustment) {
        return;
    }
    let min_y_limit = dot_min - dot_height / 8;
    move_contours_up(outline, &extrema, min_y_limit, adjustment);
}

/// Lowercase accent height limit: two-thirds of the x-height zone, from its
/// overshoot top to its overshoot bottom. `None` when the style has no x-height
/// zones, in which case the step is skipped.
fn accent_height_limit(blues: &ScaledBlues) -> Option<i32> {
    // The x-height top carries the `ADJUSTMENT` marker, as in FreeType.
    let top = blues.iter().find(|blue| {
        blue.is_active && blue.zones.is_top_like() && blue.zones.contains(BlueZones::ADJUSTMENT)
    })?;
    // The baseline is the highest non-top zone; descenders lie below it.
    let bottom = blues
        .iter()
        .filter(|blue| blue.is_active && !blue.zones.is_top_like())
        .max_by_key(|blue| blue.overshoot.scaled)?;
    Some(2 * (top.overshoot.scaled - bottom.overshoot.scaled) / 3)
}

/// The vertical extent of each contour, as `(min_y, max_y)` on hinted `y`.
fn contour_y_extrema(outline: &Outline) -> Vec<(i32, i32)> {
    outline
        .contours
        .iter()
        .map(|contour| {
            let points = &outline.points[contour.range()];
            let min_y = points.iter().map(|point| point.y).min().unwrap_or(i32::MAX);
            let max_y = points.iter().map(|point| point.y).max().unwrap_or(i32::MIN);
            (min_y, max_y)
        })
        .collect()
}

/// The contour with the highest top, breaking ties by the higher bottom, as
/// FreeType's `af_find_highest_contour` does.
fn highest_contour(extrema: &[(i32, i32)]) -> Option<usize> {
    let mut highest: Option<usize> = None;
    for (ix, &(min_y, max_y)) in extrema.iter().enumerate() {
        let better = match highest {
            None => true,
            Some(current) => {
                let (current_min, current_max) = extrema[current];
                max_y > current_max || (max_y == current_max && min_y > current_min)
            }
        };
        if better {
            highest = Some(ix);
        }
    }
    highest
}

/// Whether contour `dot` overlaps the others horizontally, as FreeType's
/// `af_check_contour_horizontal_overlap` decides.
fn horizontally_overlaps_others(outline: &Outline, dot: usize) -> bool {
    let (mut dot_min, mut dot_max) = (i32::MAX, i32::MIN);
    let (mut others_min, mut others_max) = (i32::MAX, i32::MIN);
    for (ix, contour) in outline.contours.iter().enumerate() {
        let points = &outline.points[contour.range()];
        // Dimensionless contours are ignored.
        if points.len() <= 2 {
            continue;
        }
        for point in points {
            if ix == dot {
                dot_min = dot_min.min(point.x);
                dot_max = dot_max.max(point.x);
            } else {
                others_min = others_min.min(point.x);
                others_max = others_max.max(point.x);
            }
        }
    }
    (others_min <= dot_max && dot_max <= others_max)
        || (others_min <= dot_min && dot_min <= others_max)
        || (dot_max >= others_max && dot_min <= others_min)
}

/// Moves every contour that lies entirely above `min_y_limit` by `delta`.
fn move_contours_up(outline: &mut Outline, extrema: &[(i32, i32)], min_y_limit: i32, delta: i32) {
    for (ix, &(min_y, max_y)) in extrema.iter().enumerate() {
        if min_y < max_y && min_y > min_y_limit {
            let range = outline.contours[ix].range();
            for point in &mut outline.points[range] {
                point.y += delta;
            }
        }
    }
}
