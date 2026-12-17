//! Split MarkBasePos table in a graph
use crate::{
    graph::{
        coverage_graph::{add_new_coverage, coverage_glyphs, make_coverage},
        layout::DataBytes,
        Graph, RepackError,
    },
    serialize::{LinkWidth, ObjIdx},
    FastHashMap,
};
use read_fonts::{
    collections::IntSet,
    types::{FixedSize, GlyphId, Offset16},
};

// output only contains new subtable indices
// ref:<https://github.com/harfbuzz/harfbuzz/blob/fa2908bf16d2ccd6623f4d575455fea72a1a722b/src/graph/markbasepos-graph.hh#L214>
pub(crate) fn split_markbase_pos(
    graph: &mut Graph,
    table_idx: ObjIdx,
) -> Result<Vec<ObjIdx>, RepackError> {
    let Some(mut table_info) = get_table_info(graph, table_idx) else {
        return Ok(Vec::new());
    };

    let split_points = compute_split_points(graph, &table_info)?;
    if split_points.is_empty() {
        return Ok(Vec::new());
    }

    // we need to duplicate shared subtables before mutating them
    // MarkArray/BaseArray
    table_info.mark_array_idx = graph.unshared_child(
        table_idx,
        table_info.mark_array_idx,
        MarkBasePosFormat1::MARK_ARRAY_OFFSET_POS,
    )?;
    table_info.base_array_idx = graph.unshared_child(
        table_idx,
        table_info.base_array_idx,
        MarkBasePosFormat1::BASE_ARRAY_OFFSET_POS,
    )?;

    let mark_cov_glyphs = coverage_glyphs(graph, table_info.mark_coverage_idx)?;
    let num_split_points = split_points.len();
    // Group marks by the new subtable their class moves to in a single pass.
    let mut split_marks = vec![Vec::new(); num_split_points];
    for ((i, &g), &class) in mark_cov_glyphs
        .iter()
        .enumerate()
        .zip(table_info.mark_classes.iter())
    {
        let class_usize = class as usize;
        if class_usize < split_points[0] || class_usize >= table_info.mark_class_count {
            continue;
        }
        let split_idx = split_points.partition_point(|&p| p <= class_usize) - 1;
        split_marks[split_idx].push((i, g, class));
    }

    let mut out: Vec<ObjIdx> = Vec::with_capacity(num_split_points);
    let mut mark_targets: Vec<Option<(ObjIdx, u32)>> =
        vec![None; mark_cov_glyphs.len().min(table_info.mark_classes.len())];
    let mut new_base_arrays: Vec<ObjIdx> = Vec::with_capacity(num_split_points);
    for (i, marks) in split_marks.iter().enumerate() {
        // [start,end) range
        let start = split_points[i];
        let end = if i < num_split_points - 1 {
            split_points[i + 1]
        } else {
            table_info.mark_class_count
        };

        let (new_idx, new_base_array_idx) = clone_range(
            graph,
            &table_info,
            start as u16,
            end as u16,
            marks,
            &mut mark_targets,
        )?;
        out.push(new_idx);
        new_base_arrays.push(new_base_array_idx);
    }

    // Move MarkArray and BaseArray anchor links to all new subtables in one pass each.
    let mark_start_pos = MarkArray::MIN_SIZE as u32 + 2;
    graph.distribute_children(table_info.mark_array_idx, Offset16::RAW_BYTE_LEN, |pos| {
        let offset = pos.checked_sub(mark_start_pos)?;
        let (mark_idx, rem) = (offset / 4, offset % 4);
        if rem != 0 {
            return None;
        }
        mark_targets.get(mark_idx as usize).copied().flatten()
    })?;

    let base_start_pos = BaseArray::MIN_SIZE as u32;
    let org_class_count = table_info.mark_class_count;
    let base_count = table_info.base_count;
    graph.distribute_children(table_info.base_array_idx, Offset16::RAW_BYTE_LEN, |pos| {
        let offset = pos.checked_sub(base_start_pos)? as usize;
        let (anchor_idx, rem) = (offset / 2, offset % 2);
        if rem != 0 || org_class_count == 0 {
            return None;
        }
        let (base_idx, class) = (anchor_idx / org_class_count, anchor_idx % org_class_count);
        if base_idx >= base_count || class < split_points[0] {
            return None;
        }
        let split_idx = split_points.partition_point(|&p| p <= class) - 1;
        let start_class = split_points[split_idx];
        let end_class = split_points
            .get(split_idx + 1)
            .copied()
            .unwrap_or(org_class_count);
        let new_class_count = end_class - start_class;
        let new_anchor_idx = base_idx * new_class_count + class - start_class;
        Some((
            new_base_arrays[split_idx],
            base_start_pos + 2 * new_anchor_idx as u32,
        ))
    })?;

    shrink(graph, &table_info, &mark_cov_glyphs, split_points[0])?;
    Ok(out)
}

struct TableInfo {
    table_idx: ObjIdx,
    mark_coverage_idx: ObjIdx,
    base_coverage_idx: ObjIdx,
    mark_array_idx: ObjIdx,
    base_array_idx: ObjIdx,
    mark_class_count: usize,
    base_count: usize,
    class_mark_indices: Vec<IntSet<u16>>,
    mark_classes: Vec<u16>,
}

fn get_table_info(graph: &mut Graph, table_idx: ObjIdx) -> Option<TableInfo> {
    // Format 2 places its offsets elsewhere; only format 1 is split.
    let format = graph.vertex_data(table_idx)?.get(..2)?;
    if format != [0, 1] {
        return None;
    }
    let mut mark_coverage_idx = None;
    let mut base_coverage_idx = None;
    let mut mark_array_idx = None;
    let mut base_array_idx = None;

    for l in graph.vertex(table_idx)?.real_links() {
        match l.position() {
            MarkBasePosFormat1::MARK_COVERAGE_OFFSET_POS => mark_coverage_idx = Some(l.obj_idx()),
            MarkBasePosFormat1::BASE_COVERAGE_OFFSET_POS => base_coverage_idx = Some(l.obj_idx()),
            MarkBasePosFormat1::MARK_ARRAY_OFFSET_POS => mark_array_idx = Some(l.obj_idx()),
            MarkBasePosFormat1::BASE_ARRAY_OFFSET_POS => base_array_idx = Some(l.obj_idx()),
            _ => (),
        }
        if mark_coverage_idx.is_some()
            && base_coverage_idx.is_some()
            && mark_array_idx.is_some()
            && base_array_idx.is_some()
        {
            break;
        }
    }

    let mark_coverage_idx = mark_coverage_idx?;
    let base_coverage_idx = base_coverage_idx?;
    let mark_array_idx = mark_array_idx?;
    let base_array_idx = base_array_idx?;

    let mark_class_count = MarkBasePosFormat1::from_graph(graph, table_idx)
        .ok()?
        .mark_class_count() as usize;
    let base_count = BaseArray::from_graph(graph, base_array_idx, mark_class_count)
        .ok()?
        .base_count() as usize;

    let (class_mark_indices, mark_classes) =
        get_class_mark_indices_map(graph, mark_class_count, mark_array_idx).ok()?;

    Some(TableInfo {
        table_idx,
        mark_coverage_idx,
        base_coverage_idx,
        mark_array_idx,
        base_array_idx,
        mark_class_count,
        base_count,
        class_mark_indices,
        mark_classes,
    })
}

fn get_class_mark_indices_map(
    graph: &mut Graph,
    mark_class_count: usize,
    mark_array_idx: ObjIdx,
) -> Result<(Vec<IntSet<u16>>, Vec<u16>), RepackError> {
    let mark_array = MarkArray::from_graph(graph, mark_array_idx)?;
    let mark_count = mark_array.mark_count() as usize;
    let mut class_mark_indices = vec![IntSet::empty(); mark_class_count];
    let mut mark_classes = vec![0; mark_count];

    for ((i, mark_class), class) in mark_array
        .iter_mark_index_and_class()
        .zip(mark_classes.iter_mut())
    {
        class_mark_indices
            .get_mut(mark_class as usize)
            .ok_or(RepackError::ErrorReadTable)?
            .insert(i as u16);
        *class = mark_class;
    }
    Ok((class_mark_indices, mark_classes))
}

// ref:<https://github.com/harfbuzz/harfbuzz/blob/aba63bb5f8cb6cfc77ee8cfc2700b3ed9c0838ef/src/graph/markbasepos-graph.hh#L239>
fn compute_split_points(
    graph: &mut Graph,
    table_info: &TableInfo,
) -> Result<Vec<usize>, RepackError> {
    let base_cov_table_size = graph
        .vertex(table_info.base_coverage_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?
        .table_size();

    let base_size = MarkBasePosFormat1::MIN_SIZE
        + MarkArray::MIN_SIZE
        + BaseArray::MIN_SIZE
        + base_cov_table_size;

    let base_count = table_info.base_count;
    let class_mark_indices = &table_info.class_mark_indices;

    let mut partial_coverage_size = 4;
    let mut accumulated = base_size;
    let mut visited = IntSet::empty();
    let mut out = Vec::new();
    let mut queue = vec![0; graph.vertices.len()];
    for (class, mark_indices) in class_mark_indices.iter().enumerate() {
        let num_marks_for_class = mark_indices.len() as usize;
        partial_coverage_size += 2 * num_marks_for_class;

        // base record size + mark record size for this class
        let records_size = base_count * Offset16::RAW_BYTE_LEN + num_marks_for_class * 4;
        accumulated += records_size
            + size_of_class_anchors(
                graph,
                table_info,
                class,
                mark_indices,
                &mut visited,
                &mut queue,
            )?;
        if accumulated + partial_coverage_size > u16::MAX as usize {
            out.push(class);
            // Node sharing isn't allowed between splits, so this class, which is the first one
            // in the next subtable, has to be counted again in full: otherwise what it shares
            // with the previous subtable would be missing, and what it shares with the
            // following classes would be counted twice.
            visited.clear();
            accumulated = base_size
                + records_size
                + size_of_class_anchors(
                    graph,
                    table_info,
                    class,
                    mark_indices,
                    &mut visited,
                    &mut queue,
                )?;
            partial_coverage_size = 4 + 2 * num_marks_for_class;
        }
    }
    Ok(out)
}

// Size of the base and mark anchors of a mark class that are not in visited yet.
fn size_of_class_anchors(
    graph: &mut Graph,
    table_info: &TableInfo,
    class: usize,
    mark_indices: &IntSet<u16>,
    visited: &mut IntSet<u32>,
    queue: &mut Vec<ObjIdx>,
) -> Result<usize, RepackError> {
    let mut size = 0;
    for i in 0..table_info.base_count {
        let pos = 2 + (i * table_info.mark_class_count + class) * Offset16::RAW_BYTE_LEN;
        let Some(base_anchor_idx) = graph.index_for_position(table_info.base_array_idx, pos as u32)
        else {
            continue;
        };
        size += graph.find_subgraph_size(base_anchor_idx, visited, queue, u16::MAX)?;
    }

    for idx in mark_indices.iter() {
        let Some(mark_anchor_idx) =
            graph.index_for_position(table_info.mark_array_idx, 4 + 4 * idx as u32)
        else {
            continue;
        };
        size += graph.find_subgraph_size(mark_anchor_idx, visited, queue, u16::MAX)?;
    }
    Ok(size)
}

// Create a new MarkBasePos that has all of the data for classes from [start, end).
// `marks` holds `(mark_index, glyph, class)` entries for classes in [start, end) in Coverage order.
// ref:<https://github.com/harfbuzz/harfbuzz/blob/aba63bb5f8cb6cfc77ee8cfc2700b3ed9c0838ef/src/graph/markbasepos-graph.hh#L412>
fn clone_range(
    graph: &mut Graph,
    table_info: &TableInfo,
    start: u16,
    end: u16,
    marks: &[(usize, GlyphId, u16)],
    mark_targets: &mut [Option<(ObjIdx, u32)>],
) -> Result<(ObjIdx, ObjIdx), RepackError> {
    let new_markbase_pos_idx = graph.new_vertex(MarkBasePosFormat1::MIN_SIZE)?;
    let new_mark_class_count = end - start;

    let mut new_markbase_pos = MarkBasePosFormat1::from_graph(graph, new_markbase_pos_idx)?;
    new_markbase_pos.set_format(1);
    new_markbase_pos.set_mark_class_count(new_mark_class_count);

    // link to base coverage
    graph.add_parent_child_link(
        new_markbase_pos_idx,
        table_info.base_coverage_idx,
        LinkWidth::Two,
        MarkBasePosFormat1::BASE_COVERAGE_OFFSET_POS,
        false,
    )?;

    // add new mark coverage
    let cap = marks.len();
    let mut new_mark_glyphs = Vec::with_capacity(cap);
    let mut mark_classes = Vec::with_capacity(cap);
    for &(i, g, class) in marks {
        new_mark_glyphs.push(g);
        mark_classes.push((i, class));
    }

    add_new_coverage(
        graph,
        &new_mark_glyphs,
        new_markbase_pos_idx,
        LinkWidth::Two,
        MarkBasePosFormat1::MARK_COVERAGE_OFFSET_POS,
    )?;

    add_new_mark_array(
        graph,
        new_markbase_pos_idx,
        &mark_classes,
        start,
        mark_targets,
    )?;

    let new_base_array_idx = add_base_array(
        graph,
        new_markbase_pos_idx,
        table_info,
        start as usize,
        end as usize,
    )?;
    Ok((new_markbase_pos_idx, new_base_array_idx))
}

fn add_new_mark_array(
    graph: &mut Graph,
    parent_idx: ObjIdx,
    org_mark_idx_classes: &[(usize, u16)],
    start_class: u16,
    mark_targets: &mut [Option<(ObjIdx, u32)>],
) -> Result<(), RepackError> {
    let new_mark_count = org_mark_idx_classes.len();
    let new_mark_array_size = MarkArray::MIN_SIZE + 4 * new_mark_count;
    let new_mark_array_idx = graph.new_vertex(new_mark_array_size)?;

    let mut new_mark_array = MarkArray::from_graph(graph, new_mark_array_idx)?;
    new_mark_array.set_mark_count(new_mark_count as u16);

    for (i, &(_, org_class)) in org_mark_idx_classes.iter().enumerate() {
        new_mark_array.set_mark_class(i, org_class - start_class);
    }

    let start_pos = MarkArray::MIN_SIZE as u32 + 2;
    for (new_idx, &(old_mark_idx, _)) in org_mark_idx_classes.iter().enumerate() {
        if let Some(slot) = mark_targets.get_mut(old_mark_idx) {
            *slot = Some((new_mark_array_idx, start_pos + new_idx as u32 * 4));
        }
    }

    graph.add_parent_child_link(
        parent_idx,
        new_mark_array_idx,
        LinkWidth::Two,
        MarkBasePosFormat1::MARK_ARRAY_OFFSET_POS,
        false,
    )
}

fn add_base_array(
    graph: &mut Graph,
    parent_idx: ObjIdx,
    table_info: &TableInfo,
    start_class: usize,
    end_class: usize,
) -> Result<ObjIdx, RepackError> {
    let new_class_count = end_class - start_class;
    let base_count = table_info.base_count;

    let new_base_array_size = BaseArray::MIN_SIZE + 2 * base_count * new_class_count;
    let new_base_array_idx = graph.new_vertex(new_base_array_size)?;

    let mut new_base_array = BaseArray::from_graph(graph, new_base_array_idx, new_class_count)?;
    new_base_array.set_base_count(base_count as u16);

    graph.add_parent_child_link(
        parent_idx,
        new_base_array_idx,
        LinkWidth::Two,
        MarkBasePosFormat1::BASE_ARRAY_OFFSET_POS,
        false,
    )?;
    Ok(new_base_array_idx)
}

fn shrink(
    graph: &mut Graph,
    table_info: &TableInfo,
    org_mark_cov_glyphs: &[GlyphId],
    shrink_point: usize,
) -> Result<(), RepackError> {
    let mut mark_base_pos = MarkBasePosFormat1::from_graph(graph, table_info.table_idx)?;
    mark_base_pos.set_mark_class_count(shrink_point as u16);
    // shrink mark coverage
    let cap = org_mark_cov_glyphs.len();
    let mut retained_mark_glyphs = Vec::with_capacity(cap);
    let mut retained_mark_classes = Vec::with_capacity(cap);
    let org_mark_classes = &table_info.mark_classes;
    for ((i, &g), &class) in org_mark_cov_glyphs
        .iter()
        .enumerate()
        .zip(org_mark_classes.iter())
        .filter(|(_, &class)| (class as usize) < shrink_point)
    {
        retained_mark_glyphs.push(g);
        retained_mark_classes.push((i, class));
    }

    make_coverage(
        graph,
        table_info.table_idx,
        table_info.mark_coverage_idx,
        MarkBasePosFormat1::MARK_COVERAGE_OFFSET_POS,
        &retained_mark_glyphs,
        0..retained_mark_glyphs.len(),
    )?;

    shrink_mark_array(graph, table_info.mark_array_idx, &retained_mark_classes)?;

    shrink_base_array(graph, table_info, shrink_point)
}

fn shrink_mark_array(
    graph: &mut Graph,
    mark_array_idx: ObjIdx,
    retained_mark_classes: &[(usize, u16)],
) -> Result<(), RepackError> {
    let mut mark_array = MarkArray::from_graph(graph, mark_array_idx)?;
    let org_mark_count = mark_array.mark_count();
    for (i, class) in retained_mark_classes.iter().map(|(_, c)| *c).enumerate() {
        mark_array.set_mark_class(i, class);
    }

    let new_mark_count = retained_mark_classes.len() as u16;
    mark_array.set_mark_count(new_mark_count);

    let mark_array_v = graph
        .mut_vertex(mark_array_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?;

    mark_array_v.tail -= 4 * (org_mark_count - new_mark_count) as usize;

    let links = &mut mark_array_v.real_links;
    let new_positions: FastHashMap<u32, u32> = retained_mark_classes
        .iter()
        .enumerate()
        .map(|(new_idx, &(old_idx, _))| (old_idx as u32 * 4 + 4, new_idx as u32 * 4 + 4))
        .collect();
    let new_links: Vec<_> = links
        .take_mapped(|pos| new_positions.get(&pos).copied())
        .into_iter()
        .map(|(new_pos, mut l)| {
            l.update_position(new_pos);
            l
        })
        .collect();

    links.extend_unsorted(&new_links);
    Ok(())
}

fn shrink_base_array(
    graph: &mut Graph,
    table_info: &TableInfo,
    shrink_point: usize,
) -> Result<(), RepackError> {
    let base_array_v = graph
        .mut_vertex(table_info.base_array_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?;

    let mark_class_count = table_info.mark_class_count;
    let base_count = table_info.base_count;
    base_array_v.tail -= (mark_class_count - shrink_point) * Offset16::RAW_BYTE_LEN * base_count;

    for l in base_array_v.real_links.sorted_iter_mut() {
        let index = (l.position() - 2) / 2;
        let base = index / mark_class_count as u32;
        let class = index % mark_class_count as u32;
        // sanity check
        if class as usize >= shrink_point {
            // should have been removed
            return Err(RepackError::ErrorSplitSubtable);
        }
        let new_index = base * shrink_point as u32 + class;
        l.update_position(BaseArray::MIN_SIZE as u32 + 2 * new_index);
    }
    Ok(())
}

struct MarkBasePosFormat1<'a>(DataBytes<'a>);

impl<'a> MarkBasePosFormat1<'a> {
    const MIN_SIZE: usize = 12;
    const FORMAT_BYTE_POS: u32 = 0;
    const MARK_COVERAGE_OFFSET_POS: u32 = 2;
    const BASE_COVERAGE_OFFSET_POS: u32 = 4;
    const MARK_CLASS_COUNT_POS: u32 = 6;
    const MARK_ARRAY_OFFSET_POS: u32 = 8;
    const BASE_ARRAY_OFFSET_POS: u32 = 10;

    fn from_graph(graph: &'a mut Graph, obj_idx: ObjIdx) -> Result<Self, RepackError> {
        let data_bytes = DataBytes::from_graph(graph, obj_idx)?;
        let markbase_pos = Self(data_bytes);

        if !markbase_pos.sanitize() {
            return Err(RepackError::ErrorReadTable);
        }

        Ok(markbase_pos)
    }

    fn sanitize(&self) -> bool {
        self.0.len() >= Self::MIN_SIZE
    }

    fn mark_class_count(&self) -> u16 {
        self.0.read_at::<u16>(Self::MARK_CLASS_COUNT_POS as usize)
    }

    fn set_format(&mut self, format: u16) {
        self.0.write_at(format, Self::FORMAT_BYTE_POS as usize);
    }

    fn set_mark_class_count(&mut self, mark_class_count: u16) {
        self.0
            .write_at(mark_class_count, Self::MARK_CLASS_COUNT_POS as usize);
    }
}

struct MarkArray<'a>(DataBytes<'a>);
impl<'a> MarkArray<'a> {
    const MIN_SIZE: usize = 2;
    const MARK_COUNT_POS: usize = 0;

    fn from_graph(graph: &'a mut Graph, obj_idx: ObjIdx) -> Result<Self, RepackError> {
        let data_bytes = DataBytes::from_graph(graph, obj_idx)?;
        let mark_array = Self(data_bytes);

        if !mark_array.sanitize() {
            return Err(RepackError::ErrorReadTable);
        }

        Ok(mark_array)
    }

    fn sanitize(&self) -> bool {
        if self.0.len() < Self::MIN_SIZE {
            return false;
        }

        let mark_count = self.mark_count();
        self.0.len() >= 2 + 4 * mark_count as usize
    }

    fn mark_count(&self) -> u16 {
        self.0.read_at::<u16>(Self::MARK_COUNT_POS)
    }

    fn set_mark_count(&mut self, mark_count: u16) {
        self.0.write_at(mark_count, Self::MARK_COUNT_POS);
    }

    // user is responsible for ensuring no out-of-bound writing
    fn set_mark_class(&mut self, mark_idx: usize, mark_class: u16) {
        let pos = Self::MIN_SIZE + mark_idx * 4;
        self.0.write_at(mark_class, pos);
    }

    fn iter_mark_index_and_class(&self) -> impl Iterator<Item = (usize, u16)> + '_ {
        let mark_count = self.mark_count() as usize;
        let mut iter = 0..mark_count;
        std::iter::from_fn(move || {
            iter.next()
                .map(|i| (i, self.0.read_at::<u16>(Self::MIN_SIZE + i * 4)))
        })
    }
}

struct BaseArray<'a>(DataBytes<'a>);
impl<'a> BaseArray<'a> {
    const MIN_SIZE: usize = 2;
    const BASE_COUNT_POS: usize = 0;

    fn from_graph(
        graph: &'a mut Graph,
        obj_idx: ObjIdx,
        class_count: usize,
    ) -> Result<Self, RepackError> {
        let data_bytes = DataBytes::from_graph(graph, obj_idx)?;
        let base_array = Self(data_bytes);

        if !base_array.sanitize(class_count) {
            return Err(RepackError::ErrorReadTable);
        }
        Ok(base_array)
    }

    fn sanitize(&self, class_count: usize) -> bool {
        let Some(payload_len) = self.0.len().checked_sub(Self::MIN_SIZE) else {
            return false;
        };

        // ref: <https://github.com/harfbuzz/harfbuzz/commit/f9fcba7272b0606a985327361c0cb8747c861db9>
        let base_count = self.base_count() as usize;
        base_count
            .checked_mul(class_count)
            .and_then(|n| n.checked_mul(Offset16::RAW_BYTE_LEN))
            .is_some_and(|required| payload_len >= required)
    }

    fn base_count(&self) -> u16 {
        self.0.read_at::<u16>(Self::BASE_COUNT_POS)
    }

    fn set_base_count(&mut self, base_count: u16) {
        self.0.write_at(base_count, Self::BASE_COUNT_POS);
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        graph::test::{add_object, add_offset},
        serialize::Serializer,
    };

    #[test]
    fn test_split_counts_shared_anchor_once_per_subtable() {
        let mark_class_count = 50_u16;
        let mut s = Serializer::new(100_000).unwrap();
        s.start_serialize().unwrap();

        // Two base anchors that don't fit in one subtable together: one for the first class and
        // one that all the others share.
        let bytes = [0_u8; 33000];
        let first = add_object(&mut s, &bytes, bytes.len(), false);
        let shared = add_object(&mut s, &bytes, bytes.len(), false);
        let mark_anchor = add_object(&mut s, &[0, 1, 0, 0, 0, 0], 6, false);

        // one base
        s.push().unwrap();
        s.embed(1_u16).unwrap();
        add_offset(&mut s, first);
        for _ in 1..mark_class_count {
            add_offset(&mut s, shared);
        }
        let base_array = s.pop_pack(false).unwrap();

        // one mark per class
        s.push().unwrap();
        s.embed(mark_class_count).unwrap();
        for class in 0..mark_class_count {
            s.embed(class).unwrap();
            add_offset(&mut s, mark_anchor);
        }
        let mark_array = s.pop_pack(false).unwrap();

        s.push().unwrap();
        s.embed(1_u16).unwrap();
        s.embed(mark_class_count).unwrap();
        for glyph in 0..mark_class_count {
            s.embed(glyph).unwrap();
        }
        let mark_coverage = s.pop_pack(false).unwrap();
        let base_coverage = add_object(&mut s, &[0, 1, 0, 1, 0, 100], 6, false);

        s.push().unwrap();
        s.embed(1_u16).unwrap();
        add_offset(&mut s, mark_coverage);
        add_offset(&mut s, base_coverage);
        s.embed(mark_class_count).unwrap();
        add_offset(&mut s, mark_array);
        add_offset(&mut s, base_array);
        s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        let table_idx = graph.root_idx();
        let new_tables = split_markbase_pos(&mut graph, table_idx).unwrap();
        // one split after the first class, all the others share a base anchor and fit together.
        assert_eq!(new_tables.len(), 1);
        let new_table = MarkBasePosFormat1::from_graph(&mut graph, new_tables[0]).unwrap();
        assert_eq!(new_table.mark_class_count(), mark_class_count - 1);
    }

    #[test]
    fn test_split_mark_classes() {
        let mark_glyph_classes: [(u16, u16); 9] = [
            (1, 2),
            (2, 4),
            (3, 3),
            (4, 0),
            (5, 5),
            (6, 1),
            (7, 2),
            (8, 4),
            (9, 3),
        ];
        let mark_class_count = 6_u16;
        let mut s = Serializer::new(1024 * 1024).unwrap();
        s.start_serialize().unwrap();

        // Each class has its own base anchor: two fit in one subtable, three don't.
        let base_anchors: Vec<_> = (0..mark_class_count)
            .map(|i| {
                let mut bytes = vec![0; 30000];
                bytes[..2].copy_from_slice(&i.to_be_bytes());
                add_object(&mut s, &bytes, bytes.len(), false)
            })
            .collect();
        let mark_anchor = add_object(&mut s, &[0, 1, 0, 0, 0, 0], 6, false);

        s.push().unwrap();
        s.embed(1_u16).unwrap();
        for &anchor in &base_anchors {
            add_offset(&mut s, anchor);
        }
        let base_array = s.pop_pack(false).unwrap();

        s.push().unwrap();
        s.embed(mark_glyph_classes.len() as u16).unwrap();
        for &(_, class) in &mark_glyph_classes {
            s.embed(class).unwrap();
            add_offset(&mut s, mark_anchor);
        }
        let mark_array = s.pop_pack(false).unwrap();

        s.push().unwrap();
        s.embed(1_u16).unwrap();
        s.embed(mark_glyph_classes.len() as u16).unwrap();
        for &(glyph, _) in &mark_glyph_classes {
            s.embed(glyph).unwrap();
        }
        let mark_coverage = s.pop_pack(false).unwrap();
        let base_coverage = add_object(&mut s, &[0, 1, 0, 1, 0, 100], 6, false);

        s.push().unwrap();
        s.embed(1_u16).unwrap();
        add_offset(&mut s, mark_coverage);
        add_offset(&mut s, base_coverage);
        s.embed(mark_class_count).unwrap();
        add_offset(&mut s, mark_array);
        add_offset(&mut s, base_array);
        s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        let table_idx = graph.root_idx();
        let new_tables = split_markbase_pos(&mut graph, table_idx).unwrap();
        assert_eq!(new_tables.len(), 2);

        // Each subtable covers the marks of its classes, in Coverage order with remapped classes.
        let expected: [&[(u16, u16)]; 3] = [
            &[(4, 0), (6, 1)],
            &[(1, 0), (3, 1), (7, 0), (9, 1)],
            &[(2, 0), (5, 1), (8, 0)],
        ];
        for (idx, expected) in std::iter::once(table_idx).chain(new_tables).zip(expected) {
            let table = MarkBasePosFormat1::from_graph(&mut graph, idx).unwrap();
            assert_eq!(table.mark_class_count(), 2);
            let mark_cov_idx = graph
                .index_for_position(idx, MarkBasePosFormat1::MARK_COVERAGE_OFFSET_POS)
                .unwrap();
            let mark_array_idx = graph
                .index_for_position(idx, MarkBasePosFormat1::MARK_ARRAY_OFFSET_POS)
                .unwrap();
            let glyphs = coverage_glyphs(&graph, mark_cov_idx).unwrap();
            let mark_array = MarkArray::from_graph(&mut graph, mark_array_idx).unwrap();
            let actual: Vec<_> = glyphs
                .into_iter()
                .zip(mark_array.iter_mark_index_and_class().map(|(_, c)| c))
                .collect();
            let expected: Vec<_> = expected
                .iter()
                .map(|&(g, class)| (GlyphId::from(g), class))
                .collect();
            assert_eq!(actual, expected);
        }
    }

    // ref: <https://github.com/harfbuzz/harfbuzz/commit/f9fcba7272b0606a985327361c0cb8747c861db9>
    #[test]
    fn base_array_sanitize_rejects_overflowing_size() {
        let check = |base_count: Option<u16>, payload_len: usize, class_count: usize| -> bool {
            let mut graph = Graph::default();
            let data = match base_count {
                Some(count) => {
                    let mut buf = Vec::with_capacity(BaseArray::MIN_SIZE + payload_len);
                    buf.extend_from_slice(&count.to_be_bytes());
                    buf.resize(BaseArray::MIN_SIZE + payload_len, 0);
                    buf
                }
                None => vec![0u8; 1],
            };
            let idx = graph.new_vertex(data.len()).unwrap();
            graph.update_vertex_data(idx, &data).unwrap();
            BaseArray::from_graph(&mut graph, idx, class_count).is_ok()
        };

        // Truncated header.
        assert!(!check(None, 0, 1));
        // Empty matrix is valid for any class count.
        assert!(check(Some(0), 0, usize::MAX));
        // Exact size vs one byte short.
        assert!(check(Some(2), 2 * 3 * Offset16::RAW_BYTE_LEN, 3));
        assert!(!check(Some(2), 2 * 3 * Offset16::RAW_BYTE_LEN - 1, 3));
        // 2 * 46341 * 46341 wraps in 32-bit arithmetic; 2 * (usize::MAX / 2) * 2 wraps on 64-bit too.
        assert!(!check(Some(46341), 46341 * 2, 46341));
        assert!(!check(Some(2), 0, usize::MAX / 2));
        assert!(!check(Some(2), 16, usize::MAX));
    }
}
