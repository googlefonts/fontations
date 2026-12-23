//! Split ligature substitution table in a graph

use crate::{
    graph::{
        coverage_graph::{coverage_glyphs, make_coverage},
        layout::DataBytes,
        Graph, RepackError,
    },
    serialize::{LinkWidth, ObjIdx},
};
use read_fonts::{
    collections::IntSet,
    types::{FixedSize, GlyphId, Offset16, Scalar},
};

// output only contains new subtable indices
// ref:<https://github.com/harfbuzz/harfbuzz/blob/e1f2565db09823794e3d8ed404c47dae0f0cd3c9/src/graph/ligature-graph.hh#L69>
pub(crate) fn split_ligature_subst(
    graph: &mut Graph,
    table_idx: ObjIdx,
) -> Result<Vec<ObjIdx>, RepackError> {
    let bytes = graph
        .vertex_data(table_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?;
    let format = u16::read(bytes.get(..2).ok_or(RepackError::ErrorReadTable)?)
        .ok_or(RepackError::ErrorReadTable)?;
    // Format 2 widens these offsets; do not interpret it as a legacy table.
    if format != 1 {
        return Ok(Vec::new());
    }
    let Some(coverage_idx) =
        graph.index_for_position(table_idx, LigatureSubstFormat1::COVERAGE_OFFSET_POS)
    else {
        return Ok(Vec::new());
    };

    let lig_set_count = LigatureSubstFormat1::from_graph(graph, table_idx)?.lig_set_count();
    let split_points = compute_split_points(graph, table_idx, lig_set_count)?;
    if split_points.is_empty() {
        return Ok(Vec::new());
    }

    let cov_glyphs = coverage_glyphs(graph, coverage_idx)?;
    let mut out: Vec<ObjIdx> = Vec::with_capacity(split_points.len());
    let mut new_subtables: Vec<(ObjIdx, ObjIdx)> = Vec::with_capacity(split_points.len());
    // Whole LigatureSet links moved from `table_idx` to new subtables, and partial Ligature
    // ranges moved out of split LigatureSets; applied in one pass per source vertex after cloning.
    let mut moved_lig_sets: Vec<Option<(ObjIdx, u32)>> = vec![None; lig_set_count as usize];
    let mut ligset_moves: Vec<LigSetMoves> = Vec::new();
    let mut ligsets_to_compact: Vec<ObjIdx> = Vec::new();
    for i in 0..split_points.len() {
        // [start,end) range
        let start = split_points[i];
        let end = if i < split_points.len() - 1 {
            split_points[i + 1]
        } else {
            (lig_set_count as u32) << 16
        };

        let can_move_first_lig_set = i != 0;
        let (new_idx, new_coverage_idx) = clone_range(
            graph,
            table_idx,
            &cov_glyphs,
            lig_set_count as usize,
            start,
            end,
            can_move_first_lig_set,
            &mut moved_lig_sets,
            &mut ligset_moves,
            &mut ligsets_to_compact,
        )?;
        out.push(new_idx);
        new_subtables.push((new_idx, new_coverage_idx));
    }

    let lig_width = Offset16::RAW_BYTE_LEN as u32;
    let lig_set_min = LigatureSet::MIN_SIZE as u32;
    for LigSetMoves { src, ranges } in ligset_moves {
        graph.distribute_children(src, Offset16::RAW_BYTE_LEN, |pos| {
            let offset = pos.checked_sub(lig_set_min)?;
            if offset % lig_width != 0 {
                return None;
            }
            let lig_idx = offset / lig_width;
            let idx = ranges.partition_point(|&(start, _, _)| start <= lig_idx);
            if idx == 0 {
                return None;
            }
            let (start, end, dst_ligset_idx) = ranges[idx - 1];
            (lig_idx < end).then(|| (dst_ligset_idx, lig_set_min + (lig_idx - start) * lig_width))
        })?;
    }

    for ligset_idx in ligsets_to_compact {
        compact_lig_set(graph, ligset_idx)?;
    }

    let lig_subst_min = LigatureSubstFormat1::MIN_SIZE as u32;
    graph.distribute_children(table_idx, Offset16::RAW_BYTE_LEN, |pos| {
        let offset = pos.checked_sub(lig_subst_min)?;
        if offset % lig_width != 0 {
            return None;
        }
        moved_lig_sets
            .get((offset / lig_width) as usize)
            .copied()
            .flatten()
    })?;

    let mut all_lig_idxes = IntSet::empty();
    for &(new_lig_subst_idx, new_coverage_idx) in &new_subtables {
        // distribute_children appends moved whole LigatureSets after any
        // trailing partial boundary LigatureSet added during clone_range,
        // leaving real_links out of position order.
        // ref: <https://github.com/harfbuzz/harfbuzz/commit/e821b15f77ce9e453a09b41e4e6252ac8b5f4cda>
        graph.vertices[new_lig_subst_idx as usize]
            .real_links
            .sort_if_needed();
        all_lig_idxes.clear();
        find_all_child_idxes(graph, new_lig_subst_idx, 2, &mut all_lig_idxes)?;
        all_lig_idxes.remove(new_lig_subst_idx);
        all_lig_idxes.remove(new_coverage_idx);
        fix_virtual_links(graph, &all_lig_idxes, coverage_idx, new_coverage_idx)?;
    }

    shrink(graph, table_idx, coverage_idx, &cov_glyphs, split_points[0])?;
    Ok(out)
}

// ref:<https://github.com/harfbuzz/harfbuzz/blob/e1f2565db09823794e3d8ed404c47dae0f0cd3c9/src/graph/ligature-graph.hh#L124>
fn compute_split_points(
    graph: &mut Graph,
    this_index: ObjIdx,
    lig_set_count: u16,
) -> Result<Vec<u32>, RepackError> {
    let mut accumulated = LigatureSubstFormat1::MIN_SIZE;
    let mut out = Vec::new();
    for i in 0..lig_set_count as u32 {
        // offset to ligature set + LigatureSet table min_size
        accumulated += Offset16::RAW_BYTE_LEN + LigatureSet::MIN_SIZE;

        let pos = LigatureSubstFormat1::MIN_SIZE + i as usize * Offset16::RAW_BYTE_LEN;
        let Some(ligset_idx) = graph.index_for_position(this_index, pos as u32) else {
            return Ok(Vec::new());
        };

        let lig_set = LigatureSet::from_graph(graph, ligset_idx)?;
        let lig_count = lig_set.lig_count();
        for j in 0..lig_count as u32 {
            let Some(lig_idx) =
                graph.index_for_position(ligset_idx, 2 + j * Offset16::RAW_BYTE_LEN as u32)
            else {
                continue;
            };

            let lig_v = graph
                .vertex(lig_idx)
                .ok_or(RepackError::GraphErrorInvalidObjIndex)?;

            let lig_size = lig_v.table_size();
            // offset to ligature + ligature table size
            accumulated += Offset16::RAW_BYTE_LEN + lig_size;
            if accumulated > u16::MAX as usize {
                out.push((i << 16) + j);

                // We're going to split such that the current ligature will be in the new sub table.
                // That means we'll have one ligature subst (base_base), one ligature set, and one liga table
                accumulated = LigatureSubstFormat1::MIN_SIZE
                    + Offset16::RAW_BYTE_LEN * 2
                    + LigatureSet::MIN_SIZE
                    + lig_size;
            }
        }
    }
    Ok(out)
}

// ref:<https://github.com/harfbuzz/harfbuzz/blob/e1f2565db09823794e3d8ed404c47dae0f0cd3c9/src/graph/ligature-graph.hh#L269>
#[allow(clippy::too_many_arguments)]
fn clone_range(
    graph: &mut Graph,
    this_index: ObjIdx,
    cov_glyphs: &[GlyphId],
    lig_set_count: usize,
    start: u32,
    end: u32,
    can_move_first_liga_set: bool,
    moved_lig_sets: &mut [Option<(ObjIdx, u32)>],
    ligset_moves: &mut Vec<LigSetMoves>,
    ligsets_to_compact: &mut Vec<ObjIdx>,
) -> Result<(ObjIdx, ObjIdx), RepackError> {
    // Create an oversized new liga subst, we'll adjust the size down later. We don't know
    // the final size until we process it but we also need it to exist while we're processing
    // so that nodes can be moved to it as needed.
    let prime_size = LigatureSubstFormat1::MIN_SIZE + lig_set_count * Offset16::RAW_BYTE_LEN;
    let new_lig_subst_idx = graph.new_vertex(prime_size)?;

    // Create a place holder coverage prime id since we need to add virtual links to it while
    // generating liga and liga sets. Afterwards it will be updated to have the correct coverage.
    let new_coverage_idx = graph.new_vertex(0)?;
    graph.add_parent_child_link(
        new_lig_subst_idx,
        new_coverage_idx,
        LinkWidth::Two,
        2,
        false,
    )?;

    let start_lig_set_idx = start >> 16;
    let start_lig_idx = start & 0xFFFF;

    let end_lig_set_idx = end >> 16;
    let end_lig_idx = end & 0xFFFF;

    let mut new_lig_set_count = 0;
    for cur_lig_set_idx in start_lig_set_idx..=end_lig_set_idx {
        let ligset_pos = LigatureSubstFormat1::MIN_SIZE as u32 + cur_lig_set_idx * 2;
        let Some(ligset_graph_index) = graph.index_for_position(this_index, ligset_pos) else {
            continue;
        };

        if cur_lig_set_idx == start_lig_set_idx {
            if end_lig_set_idx == start_lig_set_idx
                || (start_lig_idx != 0 && !can_move_first_liga_set)
            {
                // This liga set partially overlaps [start, end). We'll need to create
                // a new liga set sub table and move the intersecting ligas to it.
                // ref: <https://github.com/harfbuzz/harfbuzz/commit/d8347f079ef2739620a533a2c91bc489f0f89b28>
                let num_moved_liga = if end_lig_set_idx == start_lig_set_idx {
                    end_lig_idx.checked_sub(start_lig_idx)
                } else {
                    let num_remaining_ligas = graph
                        .vertex(ligset_graph_index)
                        .ok_or(RepackError::GraphErrorInvalidObjIndex)?
                        .real_links
                        .len() as u32;
                    num_remaining_ligas.checked_sub(start_lig_idx)
                }
                .ok_or(RepackError::ErrorSplitSubtable)?;

                let new_ligset_table_idx = create_new_ligature_set(graph, num_moved_liga as u16)?;
                // duplicate shared liga_set before mutation
                let ligset_graph_index = if graph
                    .vertex(ligset_graph_index)
                    .ok_or(RepackError::GraphErrorInvalidObjIndex)?
                    .incoming_edges()
                    > 1
                {
                    graph.remap_child(this_index, ligset_graph_index, ligset_pos)?
                } else {
                    ligset_graph_index
                };
                record_ligset_move(
                    ligset_moves,
                    ligset_graph_index,
                    (
                        start_lig_idx,
                        start_lig_idx + num_moved_liga,
                        new_ligset_table_idx,
                    ),
                );

                // link new ligset
                graph.add_parent_child_link(
                    new_lig_subst_idx,
                    new_ligset_table_idx,
                    LinkWidth::Two,
                    LigatureSubstFormat1::MIN_SIZE as u32 + new_lig_set_count * 2,
                    false,
                )?;
            } else {
                // move the entire ligature set to the new ligature table
                // no need to duplicate shared liga_set here since its data is not changed, only links are changed
                moved_lig_sets[cur_lig_set_idx as usize] = Some((
                    new_lig_subst_idx,
                    LigatureSubstFormat1::MIN_SIZE as u32 + new_lig_set_count * 2,
                ));
                ligsets_to_compact.push(ligset_graph_index);
            }
        } else if cur_lig_set_idx == end_lig_set_idx {
            if end_lig_idx == 0 {
                break;
            }
            // This liga set partially overlaps [start, end)
            let num_liga = end_lig_idx;
            let new_ligset_table_idx = create_new_ligature_set(graph, num_liga as u16)?;
            // duplicate shared liga_set before mutation
            let ligset_graph_index = if graph
                .vertex(ligset_graph_index)
                .ok_or(RepackError::GraphErrorInvalidObjIndex)?
                .incoming_edges()
                > 1
            {
                graph.remap_child(this_index, ligset_graph_index, ligset_pos)?
            } else {
                ligset_graph_index
            };
            record_ligset_move(
                ligset_moves,
                ligset_graph_index,
                (0, num_liga, new_ligset_table_idx),
            );

            // link new ligset
            graph.add_parent_child_link(
                new_lig_subst_idx,
                new_ligset_table_idx,
                LinkWidth::Two,
                LigatureSubstFormat1::MIN_SIZE as u32 + new_lig_set_count * 2,
                false,
            )?;
        } else {
            // This liga set is fully contained within [start, end)
            // We can move the entire ligaset to the new liga subset object.
            moved_lig_sets[cur_lig_set_idx as usize] = Some((
                new_lig_subst_idx,
                LigatureSubstFormat1::MIN_SIZE as u32 + new_lig_set_count * 2,
            ));
        }
        new_lig_set_count += 1;
    }

    graph.vertices[new_lig_subst_idx as usize].tail -=
        (lig_set_count - new_lig_set_count as usize) * Offset16::RAW_BYTE_LEN;
    let mut new_lig_subst = LigatureSubstFormat1::from_graph(graph, new_lig_subst_idx)?;
    new_lig_subst.set_format(1);
    new_lig_subst.set_ligset_count(new_lig_set_count as u16);

    let end_glyph = if end_lig_idx == 0 {
        end_lig_set_idx
    } else {
        end_lig_set_idx + 1
    };

    make_coverage(
        graph,
        new_lig_subst_idx,
        new_coverage_idx,
        LigatureSubstFormat1::COVERAGE_OFFSET_POS,
        cov_glyphs,
        start_lig_set_idx as usize..end_glyph as usize,
    )?;
    Ok((new_lig_subst_idx, new_coverage_idx))
}

/// Pending ligature link moves out of a single partially-split LigatureSet.
struct LigSetMoves {
    /// Graph index of the source LigatureSet vertex whose ligature links are being split.
    src: ObjIdx,
    /// Disjoint, ascending `(start_lig_idx, end_lig_idx, dst_ligset_idx)` ranges specifying
    /// ligatures `[start_lig_idx, end_lig_idx)` in `src` to move to `dst_ligset_idx` starting at
    /// `LigatureSet::MIN_SIZE`.
    ranges: Vec<(u32, u32, ObjIdx)>,
}

fn record_ligset_move(ligset_moves: &mut Vec<LigSetMoves>, src: ObjIdx, range: (u32, u32, ObjIdx)) {
    match ligset_moves.last_mut() {
        Some(entry) if entry.src == src => entry.ranges.push(range),
        _ => ligset_moves.push(LigSetMoves {
            src,
            ranges: vec![range],
        }),
    }
}

// basically shrink the original LigatureSubst table by reducing the num of liga sets and coverage glyphs
// Note additional liga sets and ligatures should have been moved to the new LigatureSubst table by clone_range(),
// Note: We assume the input LigatureSubst table(subset output) already contains virtual links to Coverage table
// since we could reuse the existing coverage table obj_idx, so no need to clear and reset virtual links
fn shrink(
    graph: &mut Graph,
    table_idx: ObjIdx,
    coverage_idx: ObjIdx,
    cov_glyphs: &[GlyphId],
    shrink_point: u32,
) -> Result<(), RepackError> {
    let end_lig_set_idx = shrink_point >> 16;
    let end_lig_idx = shrink_point & 0xFFFF;
    // adjust the num of ligatures in the last liga set if needed
    if end_lig_idx != 0 {
        let lig_set_idx = graph
            .index_for_position(
                table_idx,
                LigatureSubstFormat1::MIN_SIZE as u32 + end_lig_set_idx * 2,
            )
            .ok_or(RepackError::GraphErrorInvalidObjIndex)?;

        LigatureSet::from_graph(graph, lig_set_idx)?.reset_lig_count(end_lig_idx as u16);
        let lig_set_v = graph
            .mut_vertex(lig_set_idx)
            .ok_or(RepackError::GraphErrorInvalidObjIndex)?;

        let num_liga = lig_set_v.real_links.len();
        // sanity check: all additional links should have been moved to the new table
        // the num of real links left should equal to shrink point index
        if num_liga != end_lig_idx as usize {
            return Err(RepackError::ErrorSplitSubtable);
        }

        lig_set_v.tail = lig_set_v.head + LigatureSet::MIN_SIZE + num_liga * Offset16::RAW_BYTE_LEN;
    }

    // adjust the num of liga sets in LigatureSubst table
    // minus 1:  real link to coverage table
    let num_remaining_liga_set = graph
        .mut_vertex(table_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?
        .real_links
        .len()
        - 1;

    let num_liga_set = if end_lig_idx == 0 {
        end_lig_set_idx
    } else {
        end_lig_set_idx + 1
    };

    // sanity check
    if num_liga_set as usize != num_remaining_liga_set {
        return Err(RepackError::ErrorSplitSubtable);
    }

    LigatureSubstFormat1::from_graph(graph, table_idx)?.set_ligset_count(num_liga_set as u16);
    let table_v = graph
        .mut_vertex(table_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?;
    table_v.tail = table_v.head
        + LigatureSubstFormat1::MIN_SIZE
        + Offset16::RAW_BYTE_LEN * num_remaining_liga_set;

    let coverage_idx = fix_coverage_links(graph, table_idx, coverage_idx)?;
    make_coverage(
        graph,
        table_idx,
        coverage_idx,
        LigatureSubstFormat1::COVERAGE_OFFSET_POS,
        cov_glyphs,
        0..num_remaining_liga_set,
    )
}

// if coverage is not shared, return original coverage idx
// if coverage is shared:
// 1. clear all virtual links, create a new coverage vertex, add virtual links to it
// 2. add real link to the new coverage vertex and return the new coverage idx
fn fix_coverage_links(
    graph: &mut Graph,
    table_idx: ObjIdx,
    coverage_idx: ObjIdx,
) -> Result<ObjIdx, RepackError> {
    // check if coverage table is shared
    let coverage_is_shared = graph
        .vertex(coverage_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?
        .real_incoming_edges()
        > 1;

    if !coverage_is_shared {
        return Ok(coverage_idx);
    }

    let mut lig_idxes = IntSet::empty();
    find_all_child_idxes(graph, table_idx, 2, &mut lig_idxes)?;
    lig_idxes.remove(table_idx);
    lig_idxes.remove(coverage_idx);

    let new_coverage_idx = graph.remap_child(
        table_idx,
        coverage_idx,
        LigatureSubstFormat1::COVERAGE_OFFSET_POS,
    )?;
    fix_virtual_links(graph, &lig_idxes, coverage_idx, new_coverage_idx)?;
    Ok(new_coverage_idx)
}

fn create_new_ligature_set(graph: &mut Graph, num_liga: u16) -> Result<ObjIdx, RepackError> {
    let table_size = LigatureSet::MIN_SIZE + num_liga as usize * 2;
    let table_idx = graph.new_vertex(table_size)?;

    let table_head = graph
        .vertex(table_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?
        .head;

    graph
        .data
        .get_mut(table_head..table_head + 2)
        .ok_or(RepackError::ErrorReadTable)?
        .copy_from_slice(&num_liga.to_be_bytes());

    Ok(table_idx)
}

fn compact_lig_set(graph: &mut Graph, liga_set_index: ObjIdx) -> Result<(), RepackError> {
    let num_liga = graph
        .vertex(liga_set_index)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?
        .real_links
        .len();

    let mut lig_set = LigatureSet::from_graph(graph, liga_set_index)?;
    let old_lig_count = lig_set.lig_count() as usize;
    if old_lig_count <= num_liga {
        return Ok(());
    }
    lig_set.reset_lig_count(num_liga as u16);

    let subtract_len = (old_lig_count - num_liga) * Offset16::RAW_BYTE_LEN;

    let lig_set_v = &mut graph.vertices[liga_set_index as usize];
    let mut new_pos = LigatureSet::MIN_SIZE as u32;

    for l in lig_set_v.real_links.sorted_iter_mut() {
        l.update_position(new_pos);
        new_pos += Offset16::RAW_BYTE_LEN as u32;
    }

    lig_set_v.tail -= subtract_len;
    Ok(())
}

// find all child Ligature/ligatureSet indices
fn find_all_child_idxes(
    graph: &Graph,
    start_idx: ObjIdx,
    depth: u8,
    out: &mut IntSet<u32>,
) -> Result<(), RepackError> {
    if !out.insert(start_idx) {
        return Ok(());
    }

    if depth == 0 {
        return Ok(());
    }

    let v = graph
        .vertex(start_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?;
    for l in v.real_links() {
        find_all_child_idxes(graph, l.obj_idx(), depth - 1, out)?;
    }
    Ok(())
}

// To make sure coverage table always packed at last(after LigatureSet and Ligature tables),
// add virtual links from the new liga set and all children to the new coverage table
// clear all existing virtual links to the old coverage table
fn fix_virtual_links(
    graph: &mut Graph,
    lig_idxes: &IntSet<u32>,
    old_coverage_idx: ObjIdx,
    coverage_idx: ObjIdx,
) -> Result<(), RepackError> {
    for idx in lig_idxes.iter() {
        let v = graph
            .mut_vertex(idx)
            .ok_or(RepackError::GraphErrorInvalidObjIndex)?;

        let mut num_links_to_old_cov = 0_usize;
        // lig/liga_set might be shared, only update links to the old coverage table idx
        // deduplicate virtual_links so we keep only one virtual_link to the new coverage idx
        let mut i = 0;
        let mut found_cov_link = false;

        while i < v.virtual_links.len() {
            if v.virtual_links[i].obj_idx() == old_coverage_idx {
                if found_cov_link {
                    v.virtual_links.swap_remove(i);
                    num_links_to_old_cov += 1;
                    continue;
                } else {
                    found_cov_link = true;
                    v.virtual_links[i].update_obj_idx(coverage_idx);
                    num_links_to_old_cov += 1;
                }
            }
            i += 1;
        }

        if !found_cov_link {
            v.add_link(LinkWidth::default(), coverage_idx, 0, true);
        }

        graph
            .mut_vertex(old_coverage_idx)
            .ok_or(RepackError::GraphErrorInvalidObjIndex)?
            .remove_parent(idx, num_links_to_old_cov, true);

        graph
            .mut_vertex(coverage_idx)
            .ok_or(RepackError::GraphErrorInvalidObjIndex)?
            .add_parent(idx, true);
    }
    Ok(())
}

struct LigatureSubstFormat1<'a>(DataBytes<'a>);

impl<'a> LigatureSubstFormat1<'a> {
    const MIN_SIZE: usize = 6;
    const FORMAT_BYTE_POS: usize = 0;
    const COVERAGE_OFFSET_POS: u32 = 2;
    const LIG_SET_COUNT_POS: usize = 4;

    pub(crate) fn from_graph(graph: &'a mut Graph, obj_idx: ObjIdx) -> Result<Self, RepackError> {
        let data_bytes = DataBytes::from_graph(graph, obj_idx)?;
        let lig_subst = Self(data_bytes);

        if !lig_subst.sanitize() {
            return Err(RepackError::ErrorReadTable);
        }

        Ok(lig_subst)
    }

    fn sanitize(&self) -> bool {
        let len = self.0.len();
        if len < Self::MIN_SIZE {
            return false;
        }

        let lig_set_count = self.lig_set_count();
        len >= Self::MIN_SIZE + (lig_set_count as usize) * Offset16::RAW_BYTE_LEN
    }

    fn lig_set_count(&self) -> u16 {
        self.0.read_at::<u16>(Self::LIG_SET_COUNT_POS)
    }

    fn set_ligset_count(&mut self, lig_set_count: u16) {
        self.0.write_at(lig_set_count, Self::LIG_SET_COUNT_POS);
    }

    fn set_format(&mut self, format: u16) {
        self.0.write_at(format, Self::FORMAT_BYTE_POS);
    }
}

struct LigatureSet<'a>(DataBytes<'a>);
impl<'a> LigatureSet<'a> {
    const MIN_SIZE: usize = 2;
    const LIGATURE_COUNT_POS: usize = 0;

    fn from_graph(graph: &'a mut Graph, obj_idx: ObjIdx) -> Result<Self, RepackError> {
        let data_bytes = DataBytes::from_graph(graph, obj_idx)?;
        let lig_set = Self(data_bytes);

        if !lig_set.sanitize() {
            return Err(RepackError::ErrorReadTable);
        }
        Ok(lig_set)
    }

    fn sanitize(&self) -> bool {
        let len = self.0.len();
        if len < Self::MIN_SIZE {
            return false;
        }

        let lig_count = self.lig_count() as usize;
        len >= Self::MIN_SIZE + lig_count * Offset16::RAW_BYTE_LEN
    }

    fn lig_count(&self) -> u16 {
        self.0.read_at::<u16>(Self::LIGATURE_COUNT_POS)
    }

    fn reset_lig_count(&mut self, lig_count: u16) {
        self.0.write_at(lig_count, Self::LIGATURE_COUNT_POS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        graph::test::{add_24_offset, add_object, add_offset, add_virtual_offset, add_wide_offset},
        serialize::Serializer,
        Serialize,
    };
    use font_test_data::bebuffer::BeBuffer;
    use read_fonts::{
        tables::layout::CoverageTable,
        types::{GlyphId24, Uint24},
    };

    #[test]
    fn extended_ligatures_are_not_read_as_legacy_graph_tables() {
        let mut s = Serializer::new(1024).unwrap();
        s.start_serialize().unwrap();
        s.push().unwrap();
        CoverageTable::serialize(&mut s, &[GlyphId::new(65536)]).unwrap();
        let coverage = s.pop_pack(false).unwrap();
        let bytes = BeBuffer::new()
            .push(GlyphId24::new(70000))
            .push(2u16)
            .push(GlyphId24::new(65537));
        let ligature = add_object(&mut s, &bytes, bytes.len(), false);
        s.push().unwrap();
        s.embed(1u16).unwrap();
        add_24_offset(&mut s, ligature);
        let set = s.pop_pack(false).unwrap();
        s.push().unwrap();
        s.embed(2u16).unwrap();
        add_wide_offset(&mut s, coverage);
        s.embed(Uint24::new(1)).unwrap();
        add_24_offset(&mut s, set);
        s.pop_pack(false).unwrap();
        s.end_serialize();
        assert!(!s.in_error());
        let mut graph = Graph::from_serializer(s).unwrap();
        let root = graph.root_idx();
        assert!(split_ligature_subst(&mut graph, root).unwrap().is_empty());
    }

    // Every LigatureSet offset of the subtable points at one shared LigatureSet. It and its
    // Ligature are moved to each new subtable many times over, but must only get one virtual
    // link per new subtable.
    #[test]
    fn shared_ligature_set_gets_one_virtual_link_per_new_subtable() {
        const NUM_SETS: u16 = 300;
        const NUM_COMPONENTS: u16 = 500;
        let mut s = Serializer::new(1 << 16).unwrap();
        s.start_serialize().unwrap();
        s.push().unwrap();
        let glyphs: Vec<_> = (1..=NUM_SETS as u32).map(GlyphId::new).collect();
        CoverageTable::serialize(&mut s, &glyphs).unwrap();
        let coverage = s.pop_pack(false).unwrap();
        s.push().unwrap();
        s.embed(30000u16).unwrap();
        s.embed(NUM_COMPONENTS).unwrap();
        for _ in 1..NUM_COMPONENTS {
            s.embed(1u16).unwrap();
        }
        add_virtual_offset(&mut s, coverage);
        let ligature = s.pop_pack(false).unwrap();
        s.push().unwrap();
        s.embed(1u16).unwrap();
        add_offset(&mut s, ligature);
        add_virtual_offset(&mut s, coverage);
        let set = s.pop_pack(false).unwrap();
        s.push().unwrap();
        s.embed(1u16).unwrap();
        add_offset(&mut s, coverage);
        s.embed(NUM_SETS).unwrap();
        for _ in 0..NUM_SETS {
            add_offset(&mut s, set);
        }
        s.pop_pack(false).unwrap();
        s.end_serialize();
        assert!(!s.in_error());

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.update_parents().unwrap();
        let root = graph.root_idx();
        let new_subtables = split_ligature_subst(&mut graph, root).unwrap();
        assert_eq!(new_subtables.len(), 4);
        for idx in [set, ligature] {
            assert_eq!(
                graph.vertices[idx as usize].virtual_links.len(),
                new_subtables.len()
            );
        }
    }

    // When a cloned range contains whole LigatureSets followed by a partially
    // split trailing LigatureSet, distribute_children appends the moved whole
    // sets after the trailing partial set's link. Each subtable's real_links
    // must end up sorted by position for deterministic tie breaking.
    // ref: <https://github.com/harfbuzz/harfbuzz/commit/e821b15f77ce9e453a09b41e4e6252ac8b5f4cda>
    #[test]
    fn split_ligature_subst_keeps_real_links_sorted() {
        const NUM_SMALL: usize = 5;
        let mut s = Serializer::new(100_000).unwrap();
        s.start_serialize().unwrap();

        s.push().unwrap();
        let glyphs: Vec<_> = (0..(NUM_SMALL + 2) as u32).map(GlyphId::new).collect();
        CoverageTable::serialize(&mut s, &glyphs).unwrap();
        let coverage = s.pop_pack(false).unwrap();

        let large_bytes = vec![b'a'; 30_000];
        let large_liga = add_object(&mut s, &large_bytes, large_bytes.len(), false);
        s.push().unwrap();
        s.embed(3_u16).unwrap();
        for _ in 0..3 {
            add_offset(&mut s, large_liga);
        }
        let large_set = s.pop_pack(false).unwrap();

        let small_liga = add_object(&mut s, b"small!", 6, false);
        s.push().unwrap();
        s.embed(1_u16).unwrap();
        add_offset(&mut s, small_liga);
        let small_set = s.pop_pack(false).unwrap();

        s.push().unwrap();
        s.embed(1_u16).unwrap();
        add_offset(&mut s, coverage);
        s.embed((NUM_SMALL + 2) as u16).unwrap();
        add_offset(&mut s, large_set);
        for _ in 0..NUM_SMALL {
            add_offset(&mut s, small_set);
        }
        add_offset(&mut s, large_set);
        s.pop_pack(false).unwrap();
        s.end_serialize();
        assert!(!s.in_error());

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.update_parents().unwrap();
        let root = graph.root_idx();
        let new_subtables = split_ligature_subst(&mut graph, root).unwrap();
        assert_eq!(new_subtables.len(), 2);

        let mut total_ligas = 0_u32;
        for idx in std::iter::once(root).chain(new_subtables) {
            let v = &graph.vertices[idx as usize];
            assert!(matches!(v.real_links, crate::graph::RealLinks::Sorted(_)));
            let positions: Vec<_> = v.real_links.iter().map(|l| l.position()).collect();
            assert!(positions.windows(2).all(|w| w[0] < w[1]), "{positions:?}");
            for l in &v.real_links {
                if l.position() >= 6 {
                    total_ligas += u32::from(
                        u16::read(&graph.vertex_data(l.obj_idx()).unwrap()[..2]).unwrap(),
                    );
                }
            }
        }
        assert_eq!(total_ligas, 6 + NUM_SMALL as u32);
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/d8347f079ef2739620a533a2c91bc489f0f89b28>
    #[test]
    fn split_ligature_subst_rejects_inverted_range_with_null_offsets() {
        let mut s = Serializer::new(100_000).unwrap();
        s.start_serialize().unwrap();

        s.push().unwrap();
        CoverageTable::serialize(&mut s, &[GlyphId::new(1), GlyphId::new(2)]).unwrap();
        let coverage = s.pop_pack(false).unwrap();

        let liga_bytes = vec![b'a'; 35_000];
        let large_liga = add_object(&mut s, &liga_bytes, liga_bytes.len(), false);
        let small = add_object(&mut s, b"small!", 6, false);

        // 4 offset slots: [large_liga, null, null, large_liga] -> only 2 real links,
        // while compute_split_points splits at slot index 3 (> 2).
        s.push().unwrap();
        s.embed(4_u16).unwrap();
        add_offset(&mut s, large_liga);
        s.embed(0_u16).unwrap();
        s.embed(0_u16).unwrap();
        add_offset(&mut s, large_liga);
        let set_with_nulls = s.pop_pack(false).unwrap();

        s.push().unwrap();
        s.embed(1_u16).unwrap();
        add_offset(&mut s, small);
        let trailing_set = s.pop_pack(false).unwrap();

        s.push().unwrap();
        s.embed(1_u16).unwrap();
        add_offset(&mut s, coverage);
        s.embed(2_u16).unwrap();
        add_offset(&mut s, set_with_nulls);
        add_offset(&mut s, trailing_set);
        s.pop_pack(false).unwrap();
        s.end_serialize();
        assert!(!s.in_error());

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.update_parents().unwrap();
        let root = graph.root_idx();
        assert!(matches!(
            split_ligature_subst(&mut graph, root),
            Err(RepackError::ErrorSplitSubtable)
        ));
    }

    #[test]
    fn fix_coverage_links_unshares_same_parent_duplicate_and_repoints_virtual_links() {
        let mut s = Serializer::new(128).unwrap();
        s.start_serialize().unwrap();
        s.push().unwrap();
        CoverageTable::serialize(&mut s, &[GlyphId::new(1)]).unwrap();
        let coverage = s.pop_pack(false).unwrap();

        s.push().unwrap();
        s.embed(0_u16).unwrap();
        add_virtual_offset(&mut s, coverage);
        let set = s.pop_pack(false).unwrap();

        s.push().unwrap();
        s.embed(1_u16).unwrap();
        add_offset(&mut s, coverage);
        s.embed(2_u16).unwrap();
        add_offset(&mut s, coverage);
        add_offset(&mut s, set);
        let table = s.pop_pack(false).unwrap();
        s.end_serialize();
        assert!(!s.in_error());

        let mut graph = Graph::from_serializer(s).unwrap();
        graph.update_parents().unwrap();
        assert_eq!(graph.vertices[coverage as usize].real_incoming_edges(), 2);
        assert_eq!(graph.vertices[coverage as usize].incoming_edges(), 3);

        let new_cov = fix_coverage_links(&mut graph, table, coverage).unwrap();
        assert_ne!(new_cov, coverage);
        assert_eq!(
            graph.index_for_position(table, LigatureSubstFormat1::COVERAGE_OFFSET_POS),
            Some(new_cov)
        );
        assert_eq!(graph.index_for_position(table, 6), Some(coverage));
        assert_eq!(graph.vertices[new_cov as usize].real_incoming_edges(), 1);
        assert_eq!(graph.vertices[new_cov as usize].incoming_edges(), 2);
        assert_eq!(graph.vertices[coverage as usize].real_incoming_edges(), 1);
        assert_eq!(graph.vertices[coverage as usize].incoming_edges(), 1);
        let vlinks = &graph.vertices[set as usize].virtual_links;
        assert_eq!(vlinks.len(), 1);
        assert_eq!(vlinks[0].obj_idx(), new_cov);

        // A single remaining real edge alongside the virtual link does not duplicate again.
        assert_eq!(
            fix_coverage_links(&mut graph, table, new_cov).unwrap(),
            new_cov
        );
    }
}
