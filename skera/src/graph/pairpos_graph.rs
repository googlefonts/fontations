//! Split  PairPos table in a graph
use crate::{
    graph::{
        coverage_graph::{add_new_coverage, coverage_glyphs, make_coverage},
        layout::DataBytes,
        Graph, RepackError,
    },
    layout::{select_class_def_format_and_size, CLASSDEF_EMPTY_SIZE},
    serialize::{LinkWidth, ObjIdx, Serializer},
    Serialize,
};
use read_fonts::{
    collections::IntSet,
    tables::{
        gpos::ValueFormat,
        layout::{ClassDef, CoverageTable},
    },
    types::{FixedSize, GlyphId, Offset16, Scalar},
    FontData, FontRead,
};

#[cfg(test)]
mod extended_tests;

// output only contains new subtable indices
// ref:<https://github.com/harfbuzz/harfbuzz/blob/708bf4a0c80b9f323c9a1c8ec00ff9c2cb429b1f/src/graph/pairpos-graph.hh#L607>
pub(crate) fn split_pairpos(
    graph: &mut Graph,
    table_idx: ObjIdx,
) -> Result<Vec<ObjIdx>, RepackError> {
    let format_bytes = graph
        .vertex_data(table_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?
        .get(0..2)
        .ok_or(RepackError::ErrorReadTable)?;
    let format = u16::read(format_bytes).ok_or(RepackError::ErrorReadTable)?;
    match format {
        1 => split_format1(graph, table_idx),
        2 | 4 => split_format2(graph, table_idx),
        _ => Ok(Vec::new()),
    }
}

fn split_format1(graph: &mut Graph, table_idx: ObjIdx) -> Result<Vec<ObjIdx>, RepackError> {
    let coverage_idx = graph
        .index_for_position(table_idx, PairPosFormat1::COVERAGE_OFFSET_POS)
        .ok_or(RepackError::ErrorReadTable)?;
    let all_glyphs = coverage_glyphs(graph, coverage_idx)?;
    let num_pair_sets = PairPosFormat1::from_graph(graph, table_idx)?.num_pair_sets() as usize;
    let split_points = compute_format1_split_points(graph, table_idx, coverage_idx, num_pair_sets)?;
    if split_points.is_empty() {
        return Ok(Vec::new());
    }

    let mut new_table_indices = Vec::with_capacity(split_points.len());
    for i in 0..split_points.len() {
        let start = split_points[i];
        let end = if i + 1 < split_points.len() {
            split_points[i + 1]
        } else {
            num_pair_sets
        };
        let new_idx = clone_range_format1(graph, table_idx, start, end, &all_glyphs)?;
        new_table_indices.push(new_idx);
    }

    // Move PairSet links to all new subtables in one pass over the original table's links.
    let pair_sets_start = PairPosFormat1::PAIR_SET_OFFSETS_START;
    let width = Offset16::RAW_BYTE_LEN as u32;
    graph.distribute_children(table_idx, Offset16::RAW_BYTE_LEN, |pos| {
        let offset = pos.checked_sub(pair_sets_start)?;
        let idx = (offset / width) as usize;
        if idx < split_points[0] || idx >= num_pair_sets {
            return None;
        }
        let split_idx = split_points.partition_point(|&p| p <= idx) - 1;
        let new_pos = pair_sets_start + offset - split_points[split_idx] as u32 * width;
        Some((new_table_indices[split_idx], new_pos))
    })?;

    shrink_format1(graph, table_idx, coverage_idx, &all_glyphs, split_points[0])?;

    Ok(new_table_indices)
}

fn clone_range_format1(
    graph: &mut Graph,
    table_idx: ObjIdx,
    start: usize,
    end: usize,
    coverage_glyphs: &[GlyphId],
) -> Result<ObjIdx, RepackError> {
    let new_pair_set_count = end - start;
    let new_table_size = PairPosFormat1::MIN_SIZE + new_pair_set_count * Offset16::RAW_BYTE_LEN;
    let new_table_idx = graph.new_vertex(new_table_size)?;

    let new_cov_glyphs = coverage_glyphs
        .get(start..end)
        .ok_or(RepackError::ErrorSplitSubtable)?;
    add_new_coverage(
        graph,
        new_cov_glyphs,
        new_table_idx,
        LinkWidth::Two,
        PairPosFormat1::COVERAGE_OFFSET_POS,
    )?;

    // Copy value formats from original table
    let (v_fmt1, v_fmt2) = {
        let old_table = PairPosFormat1::from_graph(graph, table_idx)?;
        (old_table.value_format1(), old_table.value_format2())
    };

    let mut new_table = PairPosFormat1::from_graph(graph, new_table_idx)?;
    new_table.set_format(1);
    new_table.set_value_format1(v_fmt1);
    new_table.set_value_format2(v_fmt2);
    new_table.set_pair_set_count(new_pair_set_count as u16);

    Ok(new_table_idx)
}

fn compute_format1_split_points(
    graph: &mut Graph,
    table_idx: ObjIdx,
    coverage_idx: ObjIdx,
    num_pair_sets: usize,
) -> Result<Vec<usize>, RepackError> {
    if num_pair_sets == 0 {
        return Ok(Vec::new());
    }

    let coverage_table_size = graph
        .vertex(coverage_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?
        .table_size();

    let mut accumulated = PairPosFormat1::MIN_SIZE;
    let mut out = Vec::new();
    let mut visited = IntSet::empty();

    // Coverage table size estimate
    // For Format 1, it's 4 + 2 * num_glyphs
    // Since we are splitting by PairSet, each new subtable's coverage will have (end - start) glyphs
    let mut partial_coverage_size = 4;

    let mut queue = vec![0; graph.vertices.len()];
    for i in 0..num_pair_sets {
        let pos =
            PairPosFormat1::PAIR_SET_OFFSETS_START + (i as u32 * Offset16::RAW_BYTE_LEN as u32);
        let Some(pairset_idx) = graph.index_for_position(table_idx, pos) else {
            continue;
        };

        // Each PairSet adds an offset in the main table (2 bytes) and a glyph in the coverage table (2 bytes)
        partial_coverage_size += Offset16::RAW_BYTE_LEN;

        let pairset_size =
            graph.find_subgraph_size(pairset_idx, &mut visited, &mut queue, u16::MAX)?;
        accumulated += pairset_size + Offset16::RAW_BYTE_LEN;

        if accumulated + partial_coverage_size.min(coverage_table_size) > u16::MAX as usize {
            out.push(i);
            // Reset for the next subtable. Node sharing isn't allowed between splits, so this
            // PairSet, which is the first one in the next subtable, has to be counted again in
            // full: otherwise what it shares with the previous subtable would be missing, and
            // what it shares with the following PairSets would be counted twice.
            visited.clear();
            let pairset_size =
                graph.find_subgraph_size(pairset_idx, &mut visited, &mut queue, u16::MAX)?;
            accumulated = PairPosFormat1::MIN_SIZE + Offset16::RAW_BYTE_LEN + pairset_size;
            partial_coverage_size = 4 + Offset16::RAW_BYTE_LEN;
        }
    }

    Ok(out)
}

fn shrink_format1(
    graph: &mut Graph,
    table_idx: ObjIdx,
    coverage_idx: ObjIdx,
    coverage_glyphs: &[GlyphId],
    shrink_point: usize,
) -> Result<(), RepackError> {
    {
        let mut table = PairPosFormat1::from_graph(graph, table_idx)?;
        let old_pair_set_count = table.num_pair_sets() as usize;
        if shrink_point >= old_pair_set_count {
            return Ok(());
        }
        table.set_pair_set_count(shrink_point as u16);
    }

    let table_v = graph
        .mut_vertex(table_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?;
    table_v.tail = table_v.head + PairPosFormat1::MIN_SIZE + shrink_point * Offset16::RAW_BYTE_LEN;

    make_coverage(
        graph,
        table_idx,
        coverage_idx,
        PairPosFormat1::COVERAGE_OFFSET_POS,
        coverage_glyphs,
        0..shrink_point,
    )
}

#[derive(Clone, Copy)]
struct ClassPairLayout {
    format: u16,
    header_size: usize,
    value_format1_pos: usize,
    value_format2_pos: usize,
    class_def1_pos: u32,
    class_def2_pos: u32,
    class1_count_pos: usize,
    class2_count_pos: usize,
    offset_width: LinkWidth,
}

impl ClassPairLayout {
    fn for_format(format: u16) -> Option<Self> {
        match format {
            2 => Some(Self {
                format,
                header_size: 16,
                value_format1_pos: 4,
                value_format2_pos: 6,
                class_def1_pos: 8,
                class_def2_pos: 10,
                class1_count_pos: 12,
                class2_count_pos: 14,
                offset_width: LinkWidth::Two,
            }),
            4 => Some(Self {
                format,
                header_size: 22,
                value_format1_pos: 6,
                value_format2_pos: 8,
                class_def1_pos: 10,
                class_def2_pos: 14,
                class1_count_pos: 18,
                class2_count_pos: 20,
                offset_width: LinkWidth::Four,
            }),
            _ => None,
        }
    }
}

struct Format2TableInfo {
    layout: ClassPairLayout,
    table_idx: ObjIdx,
    coverage_idx: ObjIdx,
    value_format1: u16,
    value_format2: u16,
    class_def1_idx: ObjIdx,
    class_def2_idx: ObjIdx,
    class1_count: u16,
    class2_count: u16,
    glyph_classes: Vec<(GlyphId, u16)>,
    total_value_len: u32,
    v1_len: u32,
    class1_record_size: usize,
    format1_device_indices: Vec<u8>,
    format2_device_indices: Vec<u8>,
}

fn split_format2(graph: &mut Graph, table_idx: ObjIdx) -> Result<Vec<ObjIdx>, RepackError> {
    let Some(table_info) = get_table_info(graph, table_idx) else {
        return Ok(Vec::new());
    };

    let split_points = compute_format2_split_points(graph, &table_info)?;
    if split_points.is_empty() {
        return Ok(Vec::new());
    }

    // Group the glyphs by the new subtable their class moves to in a single pass, rather than
    // filtering the whole list once per split point. Each group keeps the Coverage order.
    let mut split_glyph_classes = vec![Vec::new(); split_points.len()];
    for &(g, class) in &table_info.glyph_classes {
        // Classes before the first split point stay in the original subtable.
        if class < split_points[0] || class >= table_info.class1_count {
            continue;
        }
        let i = split_points.partition_point(|&p| p <= class) - 1;
        split_glyph_classes[i].push((g, class));
    }

    let mut new_table_indices = Vec::with_capacity(split_points.len());
    for (i, glyph_classes) in split_glyph_classes.iter().enumerate() {
        let start = split_points[i];
        let end = if i + 1 < split_points.len() {
            split_points[i + 1]
        } else {
            table_info.class1_count
        };
        let new_idx = clone_range_format2(graph, start, end, glyph_classes, &table_info)?;
        new_table_indices.push(new_idx);
    }

    // Move device table links to all new subtables in one pass over the original table's links.
    let has_device_tables = !table_info.format1_device_indices.is_empty()
        || !table_info.format2_device_indices.is_empty();
    if has_device_tables && table_info.class1_record_size > 0 {
        let header_size = table_info.layout.header_size;
        let class1_record_size = table_info.class1_record_size;
        let _ = u32::try_from(header_size + table_info.class1_count as usize * class1_record_size)
            .map_err(|_| RepackError::ErrorSplitSubtable)?;
        graph.distribute_children(table_idx, Offset16::RAW_BYTE_LEN, |pos| {
            let offset = pos.checked_sub(header_size as u32)? as usize;
            let class1 = offset / class1_record_size;
            if class1 < split_points[0] as usize || class1 >= table_info.class1_count as usize {
                return None;
            }
            let split_idx = split_points.partition_point(|&p| (p as usize) <= class1) - 1;
            let new_pos = pos - (split_points[split_idx] as usize * class1_record_size) as u32;
            Some((new_table_indices[split_idx], new_pos))
        })?;
    }

    shrink_format2(graph, &table_info, split_points[0])?;
    Ok(new_table_indices)
}

fn get_table_info(graph: &mut Graph, table_idx: ObjIdx) -> Option<Format2TableInfo> {
    let format = u16::read(graph.vertex_data(table_idx)?.get(..2)?)?;
    let layout = ClassPairLayout::for_format(format)?;
    let mut coverage_idx = None;
    let mut class_def1_idx = None;
    let mut class_def2_idx = None;
    for l in graph.vertex(table_idx)?.real_links() {
        if l.position() == 2 {
            coverage_idx = Some(l.obj_idx());
        } else if l.position() == layout.class_def1_pos {
            class_def1_idx = Some(l.obj_idx());
        } else if l.position() == layout.class_def2_pos {
            class_def2_idx = Some(l.obj_idx());
        }
        if coverage_idx.is_some() && class_def1_idx.is_some() && class_def2_idx.is_some() {
            break;
        }
    }

    let coverage_idx = coverage_idx?;
    let class_def1_idx = class_def1_idx?;
    let class_def2_idx = class_def2_idx?;

    let format2_table = ClassPairPos::from_graph(graph, table_idx, layout).ok()?;
    let value_format1 = format2_table.value_format1();
    let value_format2 = format2_table.value_format2();
    let class1_count = format2_table.class1_count();
    let class2_count = format2_table.class2_count();

    let v1_len = (value_format1 & 0xFF).count_ones();
    let v2_len = (value_format2 & 0xFF).count_ones();
    let class1_record_size = (v1_len + v2_len) as usize * class2_count as usize * 2;
    let total_value_len = v1_len + v2_len;
    let format1_device_indices = get_device_table_indices(value_format1);
    let format2_device_indices = get_device_table_indices(value_format2);

    let glyph_classes = get_glyph_classes(graph, coverage_idx, class_def1_idx).ok()?;

    Some(Format2TableInfo {
        layout,
        table_idx,
        coverage_idx,
        value_format1,
        value_format2,
        class_def1_idx,
        class_def2_idx,
        class1_count,
        class2_count,
        glyph_classes,
        total_value_len,
        v1_len,
        class1_record_size,
        format1_device_indices,
        format2_device_indices,
    })
}

fn compute_format2_split_points(
    graph: &mut Graph,
    table_info: &Format2TableInfo,
) -> Result<Vec<u16>, RepackError> {
    let class_def2_table_v = graph
        .vertex(table_info.class_def2_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?;

    let class_def_2_size = class_def2_table_v.table_size();

    let mut estimator = ClassDefSizeEstimator::new(&table_info.glyph_classes);
    let has_device_tables = !table_info.format1_device_indices.is_empty()
        || !table_info.format2_device_indices.is_empty();
    if table_info.layout.format == 4 && !has_device_tables {
        return Ok(Vec::new());
    }

    let mut accumulated = table_info.layout.header_size;
    let mut split_points = Vec::new();
    let mut visited = IntSet::empty();

    let mut queue = vec![0; graph.vertices.len()];
    for i in 0..table_info.class1_count {
        let mut accumulated_delta = table_info.class1_record_size;
        let class_def_1_size = estimator.add_class_def_size(i);
        let coverage_size = estimator.coverage_size();

        if has_device_tables {
            accumulated_delta +=
                size_of_class1_children(graph, table_info, i, &mut visited, &mut queue)?;
        }

        accumulated += accumulated_delta;
        // The largest object will pack last and can exceed the size limit.
        // ref: >https://github.com/harfbuzz/harfbuzz/blob/5b6645dabbc5374ad031f8730c1f1f71e096a6a6/src/graph/pairpos-graph.hh#L274>
        let total = if table_info.layout.format == 4 {
            accumulated
        } else {
            let mut children = [coverage_size, class_def_1_size, class_def_2_size];
            children.sort_unstable();
            accumulated
                .saturating_add(children[0])
                .saturating_add(children[1])
        };

        if total >= (1 << 16) {
            if i == 0 && table_info.layout.format == 4 {
                return Err(RepackError::ErrorSplitSubtable);
            }
            split_points.push(i);
            // Node sharing isn't allowed between splits, so class i, which is the first one
            // in the next subtable, has to be counted again in full: otherwise what it shares
            // with the previous subtable would be missing, and what it shares with the
            // following classes would be counted twice.
            visited.clear();
            accumulated = table_info.layout.header_size + table_info.class1_record_size;
            if has_device_tables {
                accumulated +=
                    size_of_class1_children(graph, table_info, i, &mut visited, &mut queue)?;
            }
            estimator.reset();
            estimator.add_class_def_size(i);
        }
    }

    Ok(split_points)
}

// glyph_classes holds the glyphs of classes [start, end) with their classes, in Coverage order.
fn clone_range_format2(
    graph: &mut Graph,
    start: u16,
    end: u16,
    glyph_classes: &[(GlyphId, u16)],
    table_info: &Format2TableInfo,
) -> Result<ObjIdx, RepackError> {
    let num_new_class1 = end - start;
    let new_table_size =
        table_info.layout.header_size + (num_new_class1 as usize) * table_info.class1_record_size;
    let new_table_idx = graph.new_vertex(new_table_size)?;

    let mut new_table = ClassPairPos::from_graph(graph, new_table_idx, table_info.layout)?;
    new_table.set_format(table_info.layout.format);
    new_table.set_value_format1(table_info.value_format1);
    new_table.set_value_format2(table_info.value_format2);
    new_table.set_class1_count(num_new_class1);
    new_table.set_class2_count(table_info.class2_count);

    clone_class_records(graph, start, end, table_info, new_table_idx)?;
    // new coverage glyphs and classes
    let cap = glyph_classes.len();
    let mut new_cov_glyphs = Vec::with_capacity(cap);
    let mut gid_and_new_classes = Vec::with_capacity(cap);

    for &(g, class) in glyph_classes {
        new_cov_glyphs.push(g);
        gid_and_new_classes.push((g.to_u32(), u32::from(class - start)));
    }

    add_new_coverage(
        graph,
        &new_cov_glyphs,
        new_table_idx,
        table_info.layout.offset_width,
        2,
    )?;

    add_new_class_def(
        graph,
        new_table_idx,
        &gid_and_new_classes,
        table_info.layout.class_def1_pos,
        table_info.layout.offset_width,
    )?;

    // Link ClassDef2
    graph.add_parent_child_link(
        new_table_idx,
        table_info.class_def2_idx,
        table_info.layout.offset_width,
        table_info.layout.class_def2_pos,
        false,
    )?;

    Ok(new_table_idx)
}

fn shrink_format2(
    graph: &mut Graph,
    table_info: &Format2TableInfo,
    shrink_point: u16,
) -> Result<(), RepackError> {
    if shrink_point >= table_info.class1_count {
        return Ok(());
    }

    ClassPairPos::from_graph(graph, table_info.table_idx, table_info.layout)?
        .set_class1_count(shrink_point);
    let table_v = graph.mut_vertex(table_info.table_idx).unwrap();
    table_v.tail -=
        (table_info.class1_count - shrink_point) as usize * table_info.class1_record_size;

    let cap = table_info.glyph_classes.len();
    let mut new_cov_glyphs = Vec::with_capacity(cap);
    let mut gid_and_new_classes = Vec::with_capacity(cap);

    for &(g, class) in table_info
        .glyph_classes
        .iter()
        .filter(|(_, c)| *c < shrink_point)
    {
        new_cov_glyphs.push(g);
        gid_and_new_classes.push((g.to_u32(), u32::from(class)));
    }

    make_coverage(
        graph,
        table_info.table_idx,
        table_info.coverage_idx,
        2,
        &new_cov_glyphs,
        0..new_cov_glyphs.len(),
    )?;

    make_class_def(
        graph,
        table_info.table_idx,
        table_info.class_def1_idx,
        table_info.layout.class_def1_pos,
        &gid_and_new_classes,
    )
}

// ref: <https://github.com/harfbuzz/harfbuzz/commit/8a7a5e9baaf92b289256a92bbb603cfaf9d00b3c>
// ref: <https://github.com/harfbuzz/harfbuzz/commit/2a543ecdd482f076dc981f50650a98b408d87e41>
// ref: <https://github.com/harfbuzz/harfbuzz/commit/d2e218ac266415ff11f8db0ef0f49432a206cfba>
struct ClassDefSizeEstimator {
    class_to_glyphs: Vec<IntSet<u32>>,
    included_classes: IntSet<u16>,
    included_glyphs: IntSet<u32>,
    // The number of ranges of included_glyphs, kept up to date as classes are added.
    num_included_ranges: usize,
    // Min/max glyph IDs and total range count of included non-zero classes
    // only (class 0 is covered by Coverage, not encoded in ClassDef).
    class_def_glyph_bounds: Option<(u32, u32)>,
    num_class_def_ranges: usize,
    class_def_size: usize,
    has_wide_glyph: bool,
    coverage_size: usize,
}

impl ClassDefSizeEstimator {
    const COVERAGE_MIN_SIZE: usize = 4;

    fn new(gid_and_class: &[(GlyphId, u16)]) -> Self {
        let mut class_to_glyphs = Vec::new();
        if !gid_and_class.is_empty() {
            let num_classes = gid_and_class.iter().map(|&(_, c)| c).max().unwrap_or(0) as usize + 1;
            class_to_glyphs.resize(num_classes, IntSet::empty());
            for (gid, class) in gid_and_class {
                class_to_glyphs[*class as usize].insert(gid.to_u32());
            }
        }
        Self {
            class_to_glyphs,
            included_glyphs: IntSet::empty(),
            included_classes: IntSet::empty(),
            num_included_ranges: 0,
            class_def_glyph_bounds: None,
            num_class_def_ranges: 0,
            class_def_size: CLASSDEF_EMPTY_SIZE,
            has_wide_glyph: false,
            coverage_size: Self::COVERAGE_MIN_SIZE,
        }
    }

    fn add_class_def_size(&mut self, class: u16) -> usize {
        if !self.included_classes.insert(class) {
            return self.class_def_size;
        }

        let Some(glyphs) = self.class_to_glyphs.get(class as usize) else {
            return self.class_def_size;
        };

        if glyphs.is_empty() {
            return self.class_def_size;
        }

        // A glyph has one class, so none of these glyphs is included yet. Keep the number of
        // ranges of the included glyphs up to date as HarfBuzz does, instead of counting the
        // ranges of the whole set for every class, which is quadratic in the number of
        // classes: each range of the class adds one, and joins each neighbour that is already
        // included.
        // ref: <https://github.com/harfbuzz/harfbuzz/blob/3225861de73b08d656f11cf08508f95d90b918cf/src/graph/classdef-graph.hh#L213-L231>
        let mut min_gid = u32::MAX;
        let mut max_gid = 0_u32;
        let mut class_ranges = 0_usize;
        for range in glyphs.iter_ranges() {
            let (start, end) = (*range.start(), *range.end());
            min_gid = min_gid.min(start);
            max_gid = max_gid.max(end);
            class_ranges += 1;
            self.num_included_ranges += 1;
            let before = start.checked_sub(1);
            let after = end.checked_add(1);
            for neighbour in [before, after].into_iter().flatten() {
                if self.included_glyphs.contains(neighbour) {
                    self.num_included_ranges -= 1;
                }
            }
        }
        self.included_glyphs.union(glyphs);
        self.has_wide_glyph |= max_gid > u16::MAX as u32;
        if class != 0 {
            let (min_glyph, max_glyph) = match self.class_def_glyph_bounds {
                Some((cur_min, cur_max)) => (cur_min.min(min_gid), cur_max.max(max_gid)),
                None => (min_gid, max_gid),
            };
            self.class_def_glyph_bounds = Some((min_glyph, max_glyph));
            self.num_class_def_ranges += class_ranges;
            let span = (max_glyph - min_glyph).saturating_add(1);
            // PairPos class1 values are u16, so max_class always fits in u16.
            self.class_def_size =
                select_class_def_format_and_size(max_glyph, span, self.num_class_def_ranges, 1)
                    .map_or(usize::MAX, |(_, size)| size);
        }
        self.compute_coverage_size();

        self.class_def_size
    }

    fn coverage_size(&self) -> usize {
        self.coverage_size
    }

    fn compute_coverage_size(&mut self) {
        let glyph_size: usize = if self.has_wide_glyph { 3 } else { 2 };
        let base_size = 2 + glyph_size;
        let range_size = 3 * glyph_size;
        let glyph_count = usize::try_from(self.included_glyphs.len()).unwrap_or(usize::MAX);
        let format_1_size = base_size.saturating_add(glyph_size.saturating_mul(glyph_count));
        let format_2_size =
            base_size.saturating_add(range_size.saturating_mul(self.num_included_ranges));

        self.coverage_size = format_1_size.min(format_2_size);
    }

    fn reset(&mut self) {
        self.class_def_glyph_bounds = None;
        self.num_class_def_ranges = 0;
        self.class_def_size = CLASSDEF_EMPTY_SIZE;
        self.has_wide_glyph = false;
        self.coverage_size = Self::COVERAGE_MIN_SIZE;
        self.included_classes.clear();
        self.included_glyphs.clear();
        self.num_included_ranges = 0;
    }
}

fn get_device_table_indices(val: u16) -> Vec<u8> {
    let value_format = ValueFormat::from_bits_truncate(val);
    let mut indices = Vec::with_capacity(4);
    let mut i = 0;
    if value_format.contains(ValueFormat::X_PLACEMENT) {
        i += 1;
    }

    if value_format.contains(ValueFormat::Y_PLACEMENT) {
        i += 1;
    }

    if value_format.contains(ValueFormat::X_ADVANCE) {
        i += 1;
    }

    if value_format.contains(ValueFormat::Y_ADVANCE) {
        i += 1;
    }

    if value_format.contains(ValueFormat::X_PLACEMENT_DEVICE) {
        indices.push(i);
        i += 1;
    }

    if value_format.contains(ValueFormat::Y_PLACEMENT_DEVICE) {
        indices.push(i);
        i += 1;
    }

    if value_format.contains(ValueFormat::X_ADVANCE_DEVICE) {
        indices.push(i);
        i += 1;
    }

    if value_format.contains(ValueFormat::Y_ADVANCE_DEVICE) {
        indices.push(i);
    }

    indices
}

// Size of the device tables of all the value records of a class1 record that are not in
// visited yet.
fn size_of_class1_children(
    graph: &mut Graph,
    table_info: &Format2TableInfo,
    class1: u16,
    visited: &mut IntSet<u32>,
    queue: &mut Vec<ObjIdx>,
) -> Result<usize, RepackError> {
    let class2_count = table_info.class2_count as u32;
    let mut size = 0;
    for j in 0..class2_count {
        let value1_index = table_info.total_value_len * (class2_count * class1 as u32 + j);
        let value2_index = value1_index + table_info.v1_len;

        size += size_of_value_record_children(
            graph,
            table_info.table_idx,
            &table_info.format1_device_indices,
            table_info.layout.header_size,
            value1_index,
            visited,
            queue,
        )?;
        size += size_of_value_record_children(
            graph,
            table_info.table_idx,
            &table_info.format2_device_indices,
            table_info.layout.header_size,
            value2_index,
            visited,
            queue,
        )?;
    }
    Ok(size)
}

fn size_of_value_record_children(
    graph: &mut Graph,
    table_idx: ObjIdx,
    device_table_indices: &[u8],
    header_size: usize,
    value_record_index: u32,
    visited: &mut IntSet<u32>,
    queue: &mut Vec<ObjIdx>,
) -> Result<usize, RepackError> {
    let mut size = 0;
    let record_start_pos = header_size as u32 + value_record_index * 2;
    for &i in device_table_indices {
        let pos = record_start_pos + i as u32 * 2;
        if let Some(obj_idx) = graph.index_for_position(table_idx, pos) {
            size += graph.find_subgraph_size(obj_idx, visited, queue, u16::MAX)?;
        }
    }
    Ok(size)
}

fn clone_class_records(
    graph: &mut Graph,
    start: u16,
    end: u16,
    table_info: &Format2TableInfo,
    new_table_idx: ObjIdx,
) -> Result<(), RepackError> {
    // Copy records
    let copy_size = (end - start) as usize * table_info.class1_record_size;
    let start_pos = graph
        .vertex(table_info.table_idx)
        .ok_or(RepackError::ErrorSplitSubtable)?
        .head
        + table_info.layout.header_size
        + start as usize * table_info.class1_record_size;

    let new_pos = graph
        .vertex(new_table_idx)
        .ok_or(RepackError::ErrorSplitSubtable)?
        .head
        + table_info.layout.header_size;

    graph
        .data
        .copy_within(start_pos..start_pos + copy_size, new_pos);
    Ok(())
}

fn get_glyph_classes(
    graph: &Graph,
    coverage_idx: ObjIdx,
    class_def_idx: ObjIdx,
) -> Result<Vec<(GlyphId, u16)>, RepackError> {
    let coverage_data = graph
        .vertex_data(coverage_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?;

    let coverage_table = CoverageTable::read(FontData::new(coverage_data))
        .map_err(|_| RepackError::ErrorReadTable)?;

    let class_def_data = graph
        .vertex_data(class_def_idx)
        .ok_or(RepackError::GraphErrorInvalidObjIndex)?;
    let class_def = ClassDef::read(read_fonts::FontData::new(class_def_data))
        .map_err(|_| RepackError::ErrorReadTable)?;

    coverage_table
        .iter()
        .map(|g| {
            let class = u16::try_from(class_def.get(g)).map_err(|_| RepackError::ErrorReadTable)?;
            Ok((g, class))
        })
        .collect()
}

struct PairPosFormat1<'a>(DataBytes<'a>);
impl<'a> PairPosFormat1<'a> {
    const MIN_SIZE: usize = 10;
    const FORMAT_POS: usize = 0;
    const COVERAGE_OFFSET_POS: u32 = 2;
    const VALUE_FORMAT1_POS: usize = 4;
    const VALUE_FORMAT2_POS: usize = 6;
    const PAIR_SET_COUNT_POS: usize = 8;
    const PAIR_SET_OFFSETS_START: u32 = 10;

    fn from_graph(graph: &'a mut Graph, obj_idx: ObjIdx) -> Result<Self, RepackError> {
        let data_bytes = DataBytes::from_graph(graph, obj_idx)?;
        let pair_pos = Self(data_bytes);
        if !pair_pos.sanitize() {
            return Err(RepackError::ErrorReadTable);
        }
        Ok(pair_pos)
    }

    fn sanitize(&self) -> bool {
        self.0.len() >= Self::MIN_SIZE
    }

    fn set_format(&mut self, format: u16) {
        self.0.write_at(format, Self::FORMAT_POS);
    }

    fn value_format1(&self) -> u16 {
        self.0.read_at::<u16>(Self::VALUE_FORMAT1_POS)
    }

    fn set_value_format1(&mut self, format: u16) {
        self.0.write_at(format, Self::VALUE_FORMAT1_POS);
    }

    fn value_format2(&self) -> u16 {
        self.0.read_at::<u16>(Self::VALUE_FORMAT2_POS)
    }

    fn set_value_format2(&mut self, format: u16) {
        self.0.write_at(format, Self::VALUE_FORMAT2_POS);
    }

    fn num_pair_sets(&self) -> u16 {
        self.0.read_at::<u16>(Self::PAIR_SET_COUNT_POS)
    }

    fn set_pair_set_count(&mut self, count: u16) {
        self.0.write_at(count, Self::PAIR_SET_COUNT_POS);
    }
}

struct ClassPairPos<'a>(DataBytes<'a>, ClassPairLayout);

impl<'a> ClassPairPos<'a> {
    const FORMAT_POS: usize = 0;

    fn from_graph(
        graph: &'a mut Graph,
        obj_idx: ObjIdx,
        layout: ClassPairLayout,
    ) -> Result<Self, RepackError> {
        let data_bytes = DataBytes::from_graph(graph, obj_idx)?;
        let table = Self(data_bytes, layout);
        if !table.sanitize() {
            return Err(RepackError::ErrorReadTable);
        }
        Ok(table)
    }

    fn sanitize(&self) -> bool {
        if self.0.len() < self.1.header_size {
            return false;
        }
        let record_size =
            (self.value_format1() & 0xff).count_ones() + (self.value_format2() & 0xff).count_ones();
        u64::from(self.class1_count()) * u64::from(self.class2_count()) * u64::from(record_size) * 2
            <= (self.0.len() - self.1.header_size) as u64
    }

    fn set_format(&mut self, format: u16) {
        self.0.write_at(format, Self::FORMAT_POS);
    }

    fn value_format1(&self) -> u16 {
        self.0.read_at::<u16>(self.1.value_format1_pos)
    }

    fn set_value_format1(&mut self, val: u16) {
        self.0.write_at(val, self.1.value_format1_pos);
    }

    fn value_format2(&self) -> u16 {
        self.0.read_at::<u16>(self.1.value_format2_pos)
    }

    fn set_value_format2(&mut self, val: u16) {
        self.0.write_at(val, self.1.value_format2_pos);
    }

    fn class1_count(&self) -> u16 {
        self.0.read_at::<u16>(self.1.class1_count_pos)
    }

    fn set_class1_count(&mut self, count: u16) {
        self.0.write_at(count, self.1.class1_count_pos);
    }

    fn class2_count(&self) -> u16 {
        self.0.read_at::<u16>(self.1.class2_count_pos)
    }

    fn set_class2_count(&mut self, count: u16) {
        self.0.write_at(count, self.1.class2_count_pos);
    }
}

// Make a ClassDef table at the specified position
fn make_class_def(
    graph: &mut Graph,
    parent_idx: ObjIdx,
    dest_idx: ObjIdx,
    pos: u32,
    glyph_classes: &[(u32, u32)],
) -> Result<(), RepackError> {
    let dest_idx = graph.unshared_child(parent_idx, dest_idx, pos)?;
    let mut s = Serializer::new(glyph_classes.len() * 8 + 8)
        .map_err(|_| RepackError::ErrorRepackSerialize)?;
    s.start_serialize()
        .map_err(|_| RepackError::ErrorRepackSerialize)?;

    ClassDef::serialize(&mut s, glyph_classes).map_err(|_| RepackError::ErrorRepackSerialize)?;
    s.end_serialize();

    let classdef_data = s.copy_bytes();
    graph.update_vertex_data(dest_idx, &classdef_data)
}

fn add_new_class_def(
    graph: &mut Graph,
    parent_idx: ObjIdx,
    glyph_classes: &[(u32, u32)],
    position: u32,
    width: LinkWidth,
) -> Result<ObjIdx, RepackError> {
    let new_class_def_idx = graph.new_vertex(0)?;
    let mut s = Serializer::new(glyph_classes.len() * 8 + 8)
        .map_err(|_| RepackError::ErrorRepackSerialize)?;
    s.start_serialize()
        .map_err(|_| RepackError::ErrorRepackSerialize)?;

    ClassDef::serialize(&mut s, glyph_classes).map_err(|_| RepackError::ErrorRepackSerialize)?;
    s.end_serialize();

    let classdef_data = s.copy_bytes();
    graph.update_vertex_data(new_class_def_idx, &classdef_data)?;

    graph.add_parent_child_link(parent_idx, new_class_def_idx, width, position, false)?;
    Ok(new_class_def_idx)
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use crate::graph::test::{add_object, add_offset};

    fn actual_class_def_size(glyph_and_classes: &[(u32, u32)]) -> usize {
        let mut s = Serializer::new(100).unwrap();
        s.start_serialize().unwrap();
        ClassDef::serialize(&mut s, glyph_and_classes).unwrap();
        s.end_serialize();
        assert!(!s.in_error());
        s.copy_bytes().len()
    }

    fn actual_coverage_size(glyphs: &[GlyphId]) -> usize {
        let mut s = Serializer::new(100).unwrap();
        s.start_serialize().unwrap();

        CoverageTable::serialize(&mut s, glyphs).unwrap();
        s.end_serialize();
        s.copy_bytes().len()
    }

    fn check_add_class_def_size(glyph_and_classes: &[(GlyphId, u16)], class: u16) {
        let mut estimator = ClassDefSizeEstimator::new(glyph_and_classes);
        let est_class_def_size = estimator.add_class_def_size(class);

        let mut filtered_glyph_classes = Vec::new();
        let mut filtered_glyphs = Vec::new();
        for &(g, class) in glyph_and_classes.iter().filter(|(_, c)| *c == class) {
            filtered_glyph_classes.push((g.to_u32(), u32::from(class)));
            filtered_glyphs.push(g);
        }
        let actual_class_def_size = actual_class_def_size(&filtered_glyph_classes);
        assert_eq!(est_class_def_size, actual_class_def_size);

        let est_cov_size = estimator.coverage_size();
        let actual_cov_size = actual_coverage_size(&filtered_glyphs);
        assert_eq!(est_cov_size, actual_cov_size);
    }

    fn check_add_class_def_sizes(
        estimator: &mut ClassDefSizeEstimator,
        glyph_and_classes: &[(GlyphId, u16)],
        class: u16,
        classes: &IntSet<u16>,
    ) {
        let est_class_def_size = estimator.add_class_def_size(class);

        let mut filtered_glyph_classes = Vec::new();
        let mut filtered_glyphs = Vec::new();
        for &(g, class) in glyph_and_classes
            .iter()
            .filter(|(_, c)| classes.contains(*c))
        {
            filtered_glyph_classes.push((g.to_u32(), u32::from(class)));
            filtered_glyphs.push(g);
        }

        let actual_class_def_size = actual_class_def_size(&filtered_glyph_classes);
        assert_eq!(est_class_def_size, actual_class_def_size);

        let est_cov_size = estimator.coverage_size();
        let actual_cov_size = actual_coverage_size(&filtered_glyphs);
        assert_eq!(est_cov_size, actual_cov_size);
    }

    #[test]
    fn test_class_and_coverage_size_estimates() {
        let empty = Vec::new();
        check_add_class_def_size(&empty, 0);
        check_add_class_def_size(&empty, 1);

        let class_zero = vec![(GlyphId::from(5_u16), 0)];
        check_add_class_def_size(&class_zero, 0);

        let consecutive = [
            (GlyphId::from(4_u16), 0),
            (GlyphId::from(5_u16), 0),
            (GlyphId::from(6_u16), 1),
            (GlyphId::from(7_u16), 1),
            (GlyphId::from(8_u16), 2),
            (GlyphId::from(9_u16), 2),
            (GlyphId::from(10_u16), 2),
            (GlyphId::from(11_u16), 2),
        ];
        check_add_class_def_size(&consecutive, 0);
        check_add_class_def_size(&consecutive, 1);
        check_add_class_def_size(&consecutive, 2);

        let non_consecutive = [
            (GlyphId::from(4_u16), 0),
            (GlyphId::from(6_u16), 0),
            (GlyphId::from(8_u16), 1),
            (GlyphId::from(10_u16), 1),
            (GlyphId::from(9_u16), 2),
            (GlyphId::from(10_u16), 2),
            (GlyphId::from(11_u16), 2),
            (GlyphId::from(13_u16), 2),
        ];
        check_add_class_def_size(&non_consecutive, 0);
        check_add_class_def_size(&non_consecutive, 1);
        check_add_class_def_size(&non_consecutive, 2);

        let multiple_ranges = [
            (GlyphId::from(4_u16), 0),
            (GlyphId::from(5_u16), 0),
            (GlyphId::from(6_u16), 1),
            (GlyphId::from(7_u16), 1),
            (GlyphId::from(9_u16), 1),
            (GlyphId::from(11_u16), 1),
            (GlyphId::from(12_u16), 1),
            (GlyphId::from(13_u16), 1),
        ];
        check_add_class_def_size(&multiple_ranges, 0);
        check_add_class_def_size(&multiple_ranges, 1);

        // 24-bit glyphs: Coverage formats 3/4 and ClassDef formats 3/4.
        let high_single = [(GlyphId::new(0x10000), 1)];
        check_add_class_def_size(&high_single, 1);

        let high_consecutive = [(GlyphId::new(0x10000), 1), (GlyphId::new(0x10001), 1)];
        check_add_class_def_size(&high_consecutive, 1);

        let high_non_consecutive = [(GlyphId::new(0x10000), 1), (GlyphId::new(0x10002), 1)];
        check_add_class_def_size(&high_non_consecutive, 1);

        let high_coverage_tie = [
            (GlyphId::new(0x10000), 1),
            (GlyphId::new(0x10001), 1),
            (GlyphId::new(0x10002), 1),
        ];
        check_add_class_def_size(&high_coverage_tie, 1);

        let high_coverage_format4 = [
            (GlyphId::new(0x10000), 1),
            (GlyphId::new(0x10001), 1),
            (GlyphId::new(0x10002), 1),
            (GlyphId::new(0x10003), 1),
        ];
        check_add_class_def_size(&high_coverage_format4, 1);
    }

    #[test]
    fn test_class_zero_excluded_from_classdef_span_and_width() {
        // Class 0 widens Coverage, not ClassDef.
        for (pairs, expected_classdef_size, expected_coverage_size) in [
            (
                vec![
                    (GlyphId::new(0), 0),
                    (GlyphId::new(1), 0),
                    (GlyphId::new(2), 1),
                ],
                8,
                10,
            ),
            // High class-0 glyph widens Coverage to format 3, while ClassDef stays format 1.
            (
                vec![(GlyphId::new(5), 1), (GlyphId::new(0x10000), 0)],
                8,
                11,
            ),
            // Low class-0 glyph does not stretch a high-glyph ClassDef span.
            (
                vec![
                    (GlyphId::new(0), 0),
                    (GlyphId::new(0x10000), 1),
                    (GlyphId::new(0x10001), 1),
                ],
                13,
                14,
            ),
        ] {
            for order in [[0_u16, 1], [1, 0]] {
                let mut estimator = ClassDefSizeEstimator::new(&pairs);
                let mut classes = IntSet::empty();
                for class in order {
                    classes.insert(class);
                    check_add_class_def_sizes(&mut estimator, &pairs, class, &classes);
                }
                assert_eq!(estimator.add_class_def_size(1), expected_classdef_size);
                assert_eq!(estimator.coverage_size(), expected_coverage_size);
            }
        }

        // Format 3 vs 4 tie (span=7, ranges=3 -> 29 bytes) and reset back to narrow.
        let mixed = [
            (GlyphId::new(5), 4),
            (GlyphId::new(0x10000), 1),
            (GlyphId::new(0x10001), 1),
            (GlyphId::new(0x10002), 1),
            (GlyphId::new(0x10003), 2),
            (GlyphId::new(0x10004), 2),
            (GlyphId::new(0x10005), 2),
            (GlyphId::new(0x10006), 3),
        ];
        let mut estimator = ClassDefSizeEstimator::new(&mixed);
        let mut classes = IntSet::empty();
        for c in [1_u16, 2, 3] {
            classes.insert(c);
            check_add_class_def_sizes(&mut estimator, &mixed, c, &classes);
        }
        assert_eq!(estimator.add_class_def_size(3), 29);

        estimator.reset();
        classes.clear();
        classes.insert(4);
        check_add_class_def_sizes(&mut estimator, &mixed, 4, &classes);
    }

    #[test]
    fn test_running_class_and_coverage_size_estimates() {
        // With consecutive gids: switches formats
        let consecutive_gids = [
            // range 1-4 (f1: 8 bytes), (f2: 6 bytes)
            (GlyphId::from(1_u16), 1),
            (GlyphId::from(2_u16), 1),
            (GlyphId::from(3_u16), 1),
            (GlyphId::from(4_u16), 1),
            // (f1: 2 bytes), (f2: 6 bytes)
            (GlyphId::from(5_u16), 2),
            // (f1: 14 bytes), (f2: 6 bytes)
            (GlyphId::from(6_u16), 3),
            (GlyphId::from(7_u16), 3),
            (GlyphId::from(8_u16), 3),
            (GlyphId::from(9_u16), 3),
            (GlyphId::from(10_u16), 3),
            (GlyphId::from(11_u16), 3),
            (GlyphId::from(12_u16), 3),
        ];

        let mut estimator = ClassDefSizeEstimator::new(&consecutive_gids);
        let mut classes = IntSet::empty();
        classes.insert(1_u16);
        check_add_class_def_sizes(&mut estimator, &consecutive_gids, 1, &classes);

        classes.insert(2);
        check_add_class_def_sizes(&mut estimator, &consecutive_gids, 2, &classes);
        // check that adding the same class again works
        check_add_class_def_sizes(&mut estimator, &consecutive_gids, 2, &classes);

        classes.insert(3);
        check_add_class_def_sizes(&mut estimator, &consecutive_gids, 3, &classes);

        estimator.reset();
        classes.remove(1);
        classes.remove(3);
        check_add_class_def_sizes(&mut estimator, &consecutive_gids, 2, &classes);

        classes.insert(3);
        check_add_class_def_sizes(&mut estimator, &consecutive_gids, 3, &classes);

        // With non-consecutive gids: always uses format 2 ###
        let non_consecutive_gids = [
            // range 1-4 (f1: 8 bytes), (f2: 6 bytes)
            (GlyphId::from(1_u16), 1),
            (GlyphId::from(2_u16), 1),
            (GlyphId::from(3_u16), 1),
            (GlyphId::from(4_u16), 1),
            // (f1: 2 bytes), (f2: 12 bytes)
            (GlyphId::from(6_u16), 2),
            (GlyphId::from(8_u16), 2),
            // (f1: 14 bytes), (f2: 6 bytes)
            (GlyphId::from(9_u16), 3),
            (GlyphId::from(10_u16), 3),
            (GlyphId::from(11_u16), 3),
            (GlyphId::from(12_u16), 3),
            (GlyphId::from(13_u16), 3),
            (GlyphId::from(14_u16), 3),
            (GlyphId::from(15_u16), 3),
        ];

        let mut estimator2 = ClassDefSizeEstimator::new(&non_consecutive_gids);
        classes.clear();
        classes.insert(1_u16);
        check_add_class_def_sizes(&mut estimator2, &non_consecutive_gids, 1, &classes);

        classes.insert(2);
        check_add_class_def_sizes(&mut estimator2, &non_consecutive_gids, 2, &classes);

        classes.insert(3);
        check_add_class_def_sizes(&mut estimator2, &non_consecutive_gids, 3, &classes);

        estimator2.reset();
        classes.remove(1);
        classes.remove(3);
        check_add_class_def_sizes(&mut estimator2, &non_consecutive_gids, 2, &classes);

        classes.insert(3);
        check_add_class_def_sizes(&mut estimator2, &non_consecutive_gids, 3, &classes);
    }

    #[test]
    fn test_running_class_size_estimates_with_locally_consecutive_glyphs() {
        let gids_and_classes = [
            (GlyphId::from(1_u16), 1),
            (GlyphId::from(6_u16), 2),
            (GlyphId::from(7_u16), 3),
        ];

        let mut estimator = ClassDefSizeEstimator::new(&gids_and_classes);
        let mut classes = IntSet::empty();
        classes.insert(1_u16);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 1, &classes);

        classes.insert(2);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 2, &classes);

        classes.insert(3);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 3, &classes);

        estimator.reset();
        classes.remove(1);
        classes.remove(3);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 2, &classes);

        classes.insert(3);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 3, &classes);
    }

    #[test]
    fn test_running_coverage_size_estimates_with_merging_ranges() {
        // Adding a class whose glyphs bridge the gaps between ranges that are
        // already included must reduce the coverage range count.
        let gids_and_classes = [
            (GlyphId::from(1_u16), 1),
            (GlyphId::from(2_u16), 1),
            (GlyphId::from(3_u16), 1),
            (GlyphId::from(4_u16), 1),
            (GlyphId::from(5_u16), 2),
            (GlyphId::from(6_u16), 1),
            (GlyphId::from(7_u16), 1),
            (GlyphId::from(8_u16), 1),
            (GlyphId::from(9_u16), 1),
            (GlyphId::from(10_u16), 4),
            (GlyphId::from(11_u16), 3),
            (GlyphId::from(12_u16), 3),
            (GlyphId::from(13_u16), 3),
            (GlyphId::from(14_u16), 3),
            (GlyphId::from(15_u16), 3),
            (GlyphId::from(16_u16), 3),
        ];

        let mut estimator = ClassDefSizeEstimator::new(&gids_and_classes);
        let mut classes = IntSet::empty();
        // ranges: 1-4, 6-9
        classes.insert(1_u16);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 1, &classes);

        // ranges: 1-9
        classes.insert(2);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 2, &classes);

        // ranges: 1-9, 11-16
        classes.insert(3);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 3, &classes);

        // ranges: 1-16
        classes.insert(4);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 4, &classes);

        estimator.reset();
        classes.clear();
        // ranges: 10
        classes.insert(4);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 4, &classes);

        // ranges: 10-16
        classes.insert(3);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 3, &classes);

        // ranges: 1-4, 6-16
        classes.insert(1);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 1, &classes);

        // ranges: 1-16, re-adding an included class changes nothing
        classes.insert(2);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 2, &classes);
        check_add_class_def_sizes(&mut estimator, &gids_and_classes, 1, &classes);
    }

    #[test]
    fn test_coverage_size_estimates_with_many_fragmented_classes() {
        // One glyph per class at every other glyph id, so the included glyphs never merge into
        // fewer ranges. Recounting the ranges after each added class takes N^2 / 2 steps.
        const NUM_CLASSES: u16 = 20000;
        let gids_and_classes: Vec<_> = (1..=NUM_CLASSES)
            .map(|class| (GlyphId::from(2 * class as u32), class))
            .collect();
        let mut estimator = ClassDefSizeEstimator::new(&gids_and_classes);
        for class in 1..=NUM_CLASSES {
            estimator.add_class_def_size(class);
        }
        // format 1: a 2-byte glyph each, format 2: a range each
        assert_eq!(
            estimator.coverage_size(),
            ClassDefSizeEstimator::COVERAGE_MIN_SIZE + 2 * NUM_CLASSES as usize
        );
        estimator.reset();
        estimator.add_class_def_size(1);
        assert_eq!(
            estimator.coverage_size(),
            ClassDefSizeEstimator::COVERAGE_MIN_SIZE + 2
        );
    }

    // Two objects that don't fit in one subtable together: one for the first PairSet/class and
    // one that all the others share.
    fn add_two_large_objects(s: &mut Serializer) -> (ObjIdx, ObjIdx) {
        let bytes = [0_u8; 33000];
        (
            add_object(s, &bytes, bytes.len(), false),
            add_object(s, &bytes, bytes.len(), false),
        )
    }

    fn add_coverage(s: &mut Serializer, glyph_count: u16) -> ObjIdx {
        let glyphs: Vec<_> = (0..glyph_count).map(GlyphId::from).collect();
        s.push().unwrap();
        CoverageTable::serialize(s, &glyphs).unwrap();
        s.pop_pack(false).unwrap()
    }

    #[test]
    fn test_format1_split_counts_shared_pair_set_once_per_subtable() {
        let num_pair_sets = 50_u16;
        let mut s = Serializer::new(100_000).unwrap();
        s.start_serialize().unwrap();
        let (first, shared) = add_two_large_objects(&mut s);
        let coverage = add_coverage(&mut s, num_pair_sets);

        s.push().unwrap();
        s.embed(1_u16).unwrap();
        add_offset(&mut s, coverage);
        s.embed(0_u16).unwrap();
        s.embed(0_u16).unwrap();
        s.embed(num_pair_sets).unwrap();
        add_offset(&mut s, first);
        for _ in 1..num_pair_sets {
            add_offset(&mut s, shared);
        }
        s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        let table_idx = graph.root_idx();
        let new_tables = split_pairpos(&mut graph, table_idx).unwrap();
        // one split after the first PairSet, all the others share a PairSet and fit together.
        assert_eq!(new_tables.len(), 1);
        let new_table = PairPosFormat1::from_graph(&mut graph, new_tables[0]).unwrap();
        assert_eq!(new_table.num_pair_sets(), num_pair_sets - 1);
    }

    #[test]
    fn test_format2_split_counts_shared_device_once_per_subtable() {
        let class1_count = 50_u16;
        let mut s = Serializer::new(100_000).unwrap();
        s.start_serialize().unwrap();
        let (first, shared) = add_two_large_objects(&mut s);
        let coverage = add_coverage(&mut s, class1_count);

        let glyph_and_classes: Vec<_> = (0..u32::from(class1_count)).map(|i| (i, i)).collect();
        s.push().unwrap();
        ClassDef::serialize(&mut s, &glyph_and_classes).unwrap();
        let class_def1 = s.pop_pack(false).unwrap();
        // format 2, no ranges
        let class_def2 = add_object(&mut s, &[0, 2, 0, 0], 4, false);

        s.push().unwrap();
        s.embed(2_u16).unwrap();
        add_offset(&mut s, coverage);
        s.embed(ValueFormat::X_PLACEMENT_DEVICE.bits()).unwrap();
        s.embed(0_u16).unwrap();
        add_offset(&mut s, class_def1);
        add_offset(&mut s, class_def2);
        s.embed(class1_count).unwrap();
        s.embed(1_u16).unwrap();
        add_offset(&mut s, first);
        for _ in 1..class1_count {
            add_offset(&mut s, shared);
        }
        s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        let table_idx = graph.root_idx();
        let new_tables = split_pairpos(&mut graph, table_idx).unwrap();
        // one split after the first class, all the others share a device table and fit together.
        assert_eq!(new_tables.len(), 1);
        let layout = ClassPairLayout::for_format(2).unwrap();
        let new_table = ClassPairPos::from_graph(&mut graph, new_tables[0], layout).unwrap();
        assert_eq!(new_table.class1_count(), class1_count - 1);
    }

    #[test]
    fn test_format2_split_recounts_device_shared_with_previous_subtable() {
        let class1_count = 3_u16;
        let mut s = Serializer::new(120_000).unwrap();
        s.start_serialize().unwrap();
        let a = add_object(&mut s, &[0_u8; 20_000], 20_000, false);
        let shared = add_object(&mut s, &[0_u8; 25_000], 25_000, false);
        let b = add_object(&mut s, &[0_u8; 25_000], 25_000, false);
        let c = add_object(&mut s, &[0_u8; 25_000], 25_000, false);
        let coverage = add_coverage(&mut s, class1_count);

        let glyph_and_classes: Vec<_> = (0..u32::from(class1_count)).map(|i| (i, i)).collect();
        s.push().unwrap();
        ClassDef::serialize(&mut s, &glyph_and_classes).unwrap();
        let class_def1 = s.pop_pack(false).unwrap();
        let class_def2 = add_object(&mut s, &[0, 2, 0, 0], 4, false);

        s.push().unwrap();
        s.embed(2_u16).unwrap();
        add_offset(&mut s, coverage);
        s.embed(ValueFormat::X_PLACEMENT_DEVICE.bits()).unwrap();
        s.embed(0_u16).unwrap();
        add_offset(&mut s, class_def1);
        add_offset(&mut s, class_def2);
        s.embed(class1_count).unwrap();
        s.embed(2_u16).unwrap();
        // class 0: a + shared = 45 KB
        add_offset(&mut s, a);
        add_offset(&mut s, shared);
        // class 1: shares `shared` with class 0 and adds `b` (total 70 KB -> split at 1).
        // In the new subtable, class 1 owns both `shared` and `b` (50 KB).
        add_offset(&mut s, shared);
        add_offset(&mut s, b);
        // class 2: adds `c` (25 KB), pushing the second subtable to 75 KB -> must split at 2.
        add_offset(&mut s, c);
        add_offset(&mut s, c);
        s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        let table_idx = graph.root_idx();
        let new_tables = split_pairpos(&mut graph, table_idx).unwrap();
        assert_eq!(new_tables.len(), 2);
        let layout = ClassPairLayout::for_format(2).unwrap();
        for new_idx in new_tables {
            let new_table = ClassPairPos::from_graph(&mut graph, new_idx, layout).unwrap();
            assert_eq!(new_table.class1_count(), 1);
        }
    }

    #[test]
    fn test_split_format2_glyph_classes() {
        // glyph 4 has class 0 and glyph 9 has a class that's out of range.
        let glyph_classes = [
            (1, 2),
            (2, 4),
            (3, 3),
            (5, 5),
            (6, 1),
            (7, 2),
            (8, 4),
            (9, 7),
            (10, 3),
        ];
        let class1_count = 6_u16;

        let mut s = Serializer::new(1024 * 1024).unwrap();
        s.start_serialize().unwrap();
        s.push().unwrap();
        let glyphs: Vec<_> = (1..=10_u16).map(GlyphId::from).collect();
        CoverageTable::serialize(&mut s, &glyphs).unwrap();
        let coverage = s.pop_pack(false).unwrap();
        s.push().unwrap();
        ClassDef::serialize(&mut s, &glyph_classes).unwrap();
        let class_def1 = s.pop_pack(false).unwrap();
        s.push().unwrap();
        ClassDef::serialize(&mut s, &[(20, 1)]).unwrap();
        let class_def2 = s.pop_pack(false).unwrap();
        // Each class1 record has its own Device table: two fit in one subtable, three don't.
        let devices: Vec<_> = (0..class1_count)
            .map(|i| {
                let mut bytes = vec![0; 30000];
                bytes[..2].copy_from_slice(&i.to_be_bytes());
                add_object(&mut s, &bytes, bytes.len(), false)
            })
            .collect();
        s.push().unwrap();
        s.embed(2_u16).unwrap();
        add_offset(&mut s, coverage);
        s.embed(0x10_u16).unwrap(); // XPlaDevice
        s.embed(0_u16).unwrap();
        add_offset(&mut s, class_def1);
        add_offset(&mut s, class_def2);
        s.embed(class1_count).unwrap();
        s.embed(1_u16).unwrap();
        for &device in &devices {
            add_offset(&mut s, device);
        }
        s.pop_pack(false).unwrap();
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        let table_idx = graph.root_idx();
        let new_tables = split_pairpos(&mut graph, table_idx).unwrap();
        assert_eq!(new_tables.len(), 2);

        // Each subtable covers the glyphs of its classes, in glyph order.
        let expected: [&[(u16, u16)]; 3] = [
            &[(4, 0), (6, 1)],
            &[(1, 0), (3, 1), (7, 0), (10, 1)],
            &[(2, 0), (5, 1), (8, 0)],
        ];
        let layout = ClassPairLayout::for_format(2).unwrap();
        for (idx, expected) in std::iter::once(table_idx).chain(new_tables).zip(expected) {
            let table = ClassPairPos::from_graph(&mut graph, idx, layout).unwrap();
            assert_eq!(table.class1_count(), 2);
            let coverage_idx = graph.index_for_position(idx, 2).unwrap();
            let class_def1_idx = graph
                .index_for_position(idx, layout.class_def1_pos)
                .unwrap();
            let expected: Vec<_> = expected
                .iter()
                .map(|&(g, class)| (GlyphId::from(g), class))
                .collect();
            let actual = get_glyph_classes(&graph, coverage_idx, class_def1_idx).unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn test_split_pairpos_truncated_header() {
        let mut s = Serializer::new(16).unwrap();
        s.start_serialize().unwrap();
        add_object(&mut s, &[0x00], 1, false);
        s.end_serialize();

        let mut graph = Graph::from_serializer(s).unwrap();
        let one_byte = graph.root_idx();
        let empty = graph.new_vertex(0).unwrap();
        for idx in [empty, one_byte] {
            assert!(matches!(
                split_pairpos(&mut graph, idx),
                Err(RepackError::ErrorReadTable)
            ));
        }
    }
}
